//! `GET /api/tasks/{id}`, the admin task list, cancel, moving a queued scan
//! to the front and the event stream.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::sse::{Event, KeepAlive, Sse},
};
use futures_util::{Stream, stream};
use neo_core::dto::{ErrorCode, Fraction, Page, PlayableMedia, TaskKind, TaskSnapshot, TaskState};
use neo_db::tasks::{self as task_db, TaskRow};
use serde::Deserialize;

use super::{
    AppState, HttpError,
    extract::{AdminUser, ApiPath, ApiQuery, CurrentUser},
};
use crate::tasks::{Moved, Scheduler};

/// How often the event stream looks for changes. Progress is written at
/// most once a second, so this sees every write.
const EVENT_POLL: Duration = Duration::from_millis(500);
const EVENT_PING: Duration = Duration::from_secs(15);
const STATES: [&str; 6] = [
    "queued",
    "running",
    "done",
    "failed",
    "cancelled",
    "interrupted",
];
/// Every kind `snapshot` knows, as the list's `exclude_kind` accepts them.
const KINDS: [&str; 5] = ["scan", "probe", "transcode", "metadata", "analysis"];

fn is_terminal(state: &str) -> bool {
    matches!(state, "done" | "failed" | "cancelled" | "interrupted")
}

/// Admins see every task. Other users see only the transcode and analysis
/// tasks they asked for through `prepare` or the loudness and waveform
/// endpoints, and get 404 for anything else, so task IDs do not reveal what
/// other users play.
pub async fn get(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    ApiPath(id): ApiPath<i64>,
) -> Result<Json<TaskSnapshot>, HttpError> {
    let (row, position) = fetch_snapshot_row(state.scheduler(), id)
        .await?
        .ok_or_else(HttpError::not_found)?;
    let visible = user.is_admin
        || (matches!(row.kind.as_str(), "transcode" | "analysis")
            && state.scheduler().is_requester(id, user.id));
    if !visible {
        return Err(HttpError::not_found());
    }
    snapshot_at(row, position).map(Json)
}

/// Reads a task row paired with a consistent `queue_position`.
///
/// A queued scan enters `ScanQueue` under `scan_admission` and only leaves
/// `ScanQueue` after its DB row transitions out of `queued`. Reading the queue
/// position before the DB query and reconciling any rare miss prevents racing
/// snapshots from emitting `{ kind: "scan", state: "queued", queue_position: null }`.
async fn fetch_snapshot_row(
    scheduler: &Scheduler,
    id: i64,
) -> Result<Option<(TaskRow, Option<usize>)>, sqlx::Error> {
    let pos_before = scheduler.queue_position(id);
    let Some(row) = scheduler.get(id).await? else {
        return Ok(None);
    };
    reconcile_row(scheduler, row, pos_before).await
}

async fn reconcile_row(
    scheduler: &Scheduler,
    row: TaskRow,
    pos_before: Option<usize>,
) -> Result<Option<(TaskRow, Option<usize>)>, sqlx::Error> {
    if row.kind != "scan" || row.state != "queued" {
        return Ok(Some((row, None)));
    }
    if let Some(pos) = scheduler.queue_position(row.id) {
        return Ok(Some((row, Some(pos))));
    }
    if pos_before.is_some() {
        // The scan was in `ScanQueue` before the DB read and left it right
        // after transitioning its row out of `queued`; re-read the new state.
        let Some(fresh) = scheduler.get(row.id).await? else {
            return Ok(None);
        };
        if fresh.state != "queued" {
            return Ok(Some((fresh, None)));
        }
        let pos = scheduler.queue_position(fresh.id).or_else(|| {
            if scheduler.is_shutting_down() {
                None
            } else {
                pos_before
            }
        });
        return Ok(Some((fresh, pos)));
    }
    if !scheduler.is_shutting_down() {
        // Wait for any in-flight scan enqueue/recovery to join `ScanQueue`.
        scheduler.sync_scan_queue().await;
        if let Some(pos) = scheduler.queue_position(row.id) {
            return Ok(Some((row, Some(pos))));
        }
        // The scan may have both joined and already transitioned out of
        // `queued` since the initial read.
        let Some(fresh) = scheduler.get(row.id).await? else {
            return Ok(None);
        };
        if fresh.state != "queued" {
            return Ok(Some((fresh, None)));
        }
        let pos = scheduler.queue_position(fresh.id);
        return Ok(Some((fresh, pos)));
    }
    Ok(Some((row, None)))
}

fn snapshot_at(row: TaskRow, position: Option<usize>) -> Result<TaskSnapshot, HttpError> {
    let kind = match row.kind.as_str() {
        "scan" => TaskKind::Scan,
        "probe" => TaskKind::Probe,
        "transcode" => TaskKind::Transcode,
        "metadata" => TaskKind::Metadata,
        "analysis" => TaskKind::Analysis,
        other => return Err(HttpError::internal(format!("unknown task kind {other:?}"))),
    };
    let state = match row.state.as_str() {
        "queued" => TaskState::Queued,
        "running" => TaskState::Running,
        "done" => TaskState::Done,
        "failed" => TaskState::Failed,
        "cancelled" => TaskState::Cancelled,
        "interrupted" => TaskState::Interrupted,
        other => return Err(HttpError::internal(format!("unknown task state {other:?}"))),
    };
    // Only a finished transcode exposes its result, as the contract says.
    let result = match (kind, state, row.result.as_deref()) {
        (TaskKind::Transcode, TaskState::Done, Some(json)) => {
            Some(serde_json::from_str::<PlayableMedia>(json).map_err(HttpError::internal)?)
        }
        _ => None,
    };
    let time = |ms: i64| ms.try_into().map_err(HttpError::internal);
    Ok(TaskSnapshot {
        id: row.id.try_into().map_err(HttpError::internal)?,
        kind,
        state,
        progress: row.progress.map(Fraction),
        message: row.message,
        result,
        queue_position: position
            .map(u32::try_from)
            .transpose()
            .map_err(HttpError::internal)?,
        created_at: time(row.created_at)?,
        updated_at: time(row.updated_at)?,
    })
}

#[derive(Deserialize)]
pub struct ListParams {
    page: Option<String>,
    page_size: Option<String>,
    state: Option<String>,
    exclude_kind: Option<String>,
}

/// The parameter's value when it is one of `allowed`, so it can go into
/// the query as it is.
fn one_of<'a>(
    name: &str,
    value: Option<&'a str>,
    allowed: &[&str],
) -> Result<Option<&'a str>, HttpError> {
    match value {
        None => Ok(None),
        Some(v) if allowed.contains(&v) => Ok(Some(v)),
        Some(v) => Err(HttpError::invalid_request(format!(
            "{name} 只能是 {}，收到 {v:?}",
            allowed.join("、")
        ))),
    }
}

pub async fn list(
    State(state): State<AppState>,
    AdminUser(_): AdminUser,
    ApiQuery(params): ApiQuery<ListParams>,
) -> Result<Json<Page<TaskSnapshot>>, HttpError> {
    let (page, page_size) =
        super::works::paging(params.page.as_deref(), params.page_size.as_deref())?;
    let filter = one_of("state", params.state.as_deref(), &STATES)?;
    let exclude_kind = one_of("exclude_kind", params.exclude_kind.as_deref(), &KINDS)?;
    let db = state.db();
    let scheduler = state.scheduler();
    let positions_before = scheduler.scan_positions();
    let total = task_db::count(db, filter, exclude_kind).await?;
    let rows = task_db::list(
        db,
        filter,
        exclude_kind,
        page_size,
        u64::from(page - 1) * u64::from(page_size),
    )
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        if row.kind == "scan" && row.state == "queued" {
            if let Some(pos) = scheduler.queue_position(row.id) {
                items.push(snapshot_at(row, Some(pos))?);
                continue;
            }
            if let Some(&pos) = positions_before.get(&row.id) {
                if filter == Some("queued") {
                    items.push(snapshot_at(row, Some(pos))?);
                    continue;
                }
                if let Some((fresh, fresh_pos)) = reconcile_row(scheduler, row, Some(pos)).await? {
                    items.push(snapshot_at(fresh, fresh_pos)?);
                }
                continue;
            }
            if let Some((fresh, fresh_pos)) = reconcile_row(scheduler, row, None).await?
                && filter.is_none_or(|wanted| fresh.state == wanted)
            {
                items.push(snapshot_at(fresh, fresh_pos)?);
            }
            continue;
        }
        items.push(snapshot_at(row, None)?);
    }
    Ok(Json(Page {
        items,
        page,
        page_size,
        total: total.try_into().map_err(HttpError::internal)?,
    }))
}

pub async fn cancel(
    State(state): State<AppState>,
    AdminUser(_): AdminUser,
    ApiPath(id): ApiPath<i64>,
) -> Result<StatusCode, HttpError> {
    let row = state
        .scheduler()
        .get(id)
        .await?
        .ok_or_else(HttpError::not_found)?;
    if is_terminal(&row.state) {
        return Err(HttpError::invalid_request("任务已经结束"));
    }
    // False only when the task ended between the read and the cancel,
    // which is the same answer as above.
    if !state.scheduler().cancel(id).await? {
        return Err(HttpError::invalid_request("任务已经结束"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Moves a queued scan to the front of the scan lane. The running scan is
/// left alone: making room for another scan means cancelling it.
pub async fn move_to_front(
    State(state): State<AppState>,
    AdminUser(_): AdminUser,
    ApiPath(id): ApiPath<i64>,
) -> Result<StatusCode, HttpError> {
    let row = state
        .scheduler()
        .get(id)
        .await?
        .ok_or_else(HttpError::not_found)?;
    if row.kind != "scan" {
        return Err(HttpError::invalid_request("只有扫描任务可以调整顺序"));
    }
    if row.state != "queued" {
        return Err(HttpError::invalid_request("扫描已经开始或已经结束"));
    }
    // NotWaiting when the scan started between the read and the move.
    match state.scheduler().move_to_front(id).await? {
        Moved::Front => Ok(StatusCode::NO_CONTENT),
        Moved::NotWaiting => Err(HttpError::invalid_request("扫描已经开始或已经结束")),
    }
}

/// A snapshot whenever the task changes, the last one when it ends, then
/// the end of the stream. The stream also ends when the server shuts down.
/// Closing the stream only ends the subscription; the task keeps running.
pub async fn events(
    State(state): State<AppState>,
    AdminUser(_): AdminUser,
    ApiPath(id): ApiPath<i64>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, HttpError> {
    let first = fetch_snapshot_row(state.scheduler(), id)
        .await?
        .ok_or_else(HttpError::not_found)?;
    let slot = state.event_streams().try_acquire_owned().map_err(|_| {
        HttpError::new(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::QueueFull,
            "同时打开的任务进度连接太多，请关闭一些再试",
        )
    })?;
    struct Watch {
        /// Held for as long as the stream is open.
        _slot: tokio::sync::OwnedSemaphorePermit,
        state: AppState,
        id: i64,
        /// The last row sent, with the queue position it was sent with.
        last: Option<(TaskRow, Option<usize>)>,
        next: Option<(TaskRow, Option<usize>)>,
        done: bool,
    }
    let start = Watch {
        _slot: slot,
        state,
        id,
        last: None,
        next: Some(first),
        done: false,
    };
    let events = stream::unfold(start, |mut w| async move {
        if w.done {
            return None;
        }
        loop {
            let (row, position) = match w.next.take() {
                Some(pair) => pair,
                None => {
                    // A queued task stays queued through shutdown, so the
                    // stream would otherwise keep the connection drain open.
                    tokio::select! {
                        () = tokio::time::sleep(EVENT_POLL) => {}
                        () = w.state.scheduler().shutting_down() => return None,
                    }
                    match fetch_snapshot_row(w.state.scheduler(), w.id).await {
                        Ok(Some(pair)) => pair,
                        // The task row is gone or the database failed: end
                        // the stream rather than spin.
                        Ok(None) | Err(_) => return None,
                    }
                }
            };
            // A queued scan moves up when one ahead of it starts, ends or is
            // moved behind it, none of which touches its own row.
            let changed = w.last.as_ref().is_none_or(|(last, last_position)| {
                (
                    &last.state,
                    last.progress,
                    &last.message,
                    last.updated_at,
                    *last_position,
                ) != (
                    &row.state,
                    row.progress,
                    &row.message,
                    row.updated_at,
                    position,
                )
            });
            if !changed {
                continue;
            }
            w.done = is_terminal(&row.state);
            let event = match snapshot_at(row.clone(), position)
                .map(|s| Event::default().event("snapshot").json_data(s))
            {
                Ok(Ok(event)) => event,
                _ => return None,
            };
            w.last = Some((row, position));
            return Some((Ok(event), w));
        }
    });
    Ok(Sse::new(events).keep_alive(KeepAlive::new().interval(EVENT_PING).text("ping")))
}
