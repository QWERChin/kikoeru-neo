//! The scan's queries (book/src/scanning.md). neo-scanner decides what to
//! write; each function here is one statement, or two that always go
//! together.

use neo_core::db::scan::*;

/// # Errors
/// Any database error.
pub async fn root_exists(read: &crate::Pool, root_id: &str) -> sqlx::Result<bool> {
    Ok(
        sqlx::query_scalar!("SELECT id FROM roots WHERE id = $1", root_id)
            .fetch_optional(read)
            .await?
            .is_some(),
    )
}

/// # Errors
/// Any database error.
pub async fn set_root_status(
    write: &crate::Pool,
    root_id: &str,
    status: &str,
    scanned_at: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE roots SET status = $1, last_scan_at = COALESCE($2, last_scan_at) WHERE id = $3",
        status,
        scanned_at,
        root_id
    )
    .execute(write)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn root_locations(read: &crate::Pool, root_id: &str) -> sqlx::Result<Vec<LocationRow>> {
    sqlx::query_as!(
        LocationRow,
        r#"SELECT id AS "id!", work_id, rel_path, missing_at IS NOT NULL AS "missing!: bool"
           FROM work_locations WHERE root_id = $1"#,
        root_id
    )
    .fetch_all(read)
    .await
}

/// # Errors
/// Any database error.
pub async fn restore_location(tx: &mut crate::Tx<'_>, location_id: i64) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE work_locations SET missing_at = NULL WHERE id = $1",
        location_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn work_by_code(tx: &mut crate::Tx<'_>, code: &str) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!("SELECT id FROM works WHERE code = $1", code)
        .fetch_optional(&mut **tx)
        .await
}

/// A work without metadata yet. Its title is the directory name.
///
/// # Errors
/// Any database error.
pub async fn insert_work(
    tx: &mut crate::Tx<'_>,
    code: &str,
    title: &str,
    now: i64,
) -> sqlx::Result<i64> {
    sqlx::query_scalar!(
        r#"INSERT INTO works (code, title, metadata_src, created_at, updated_at)
           VALUES ($1, $2, 'none', $3, $4) RETURNING id AS "id!""#,
        code,
        title,
        now,
        now
    )
    .fetch_one(&mut **tx)
    .await
}

/// # Errors
/// Any database error.
pub async fn insert_location(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
    root_id: &str,
    rel_path: &[u8],
    display: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar!(
        r#"INSERT INTO work_locations (work_id, root_id, rel_path, display_path)
           VALUES ($1, $2, $3, $4) RETURNING id AS "id!""#,
        work_id,
        root_id,
        rel_path,
        display
    )
    .fetch_one(&mut **tx)
    .await
}

/// Marks a location and its tracks missing.
///
/// # Errors
/// Any database error.
pub async fn mark_location_missing(
    tx: &mut crate::Tx<'_>,
    location_id: i64,
    now: i64,
) -> sqlx::Result<()> {
    sqlx::query!(
        // Its tracks are marked missing below, so recovery must walk it
        // again and defer progress matching until the listing is complete.
        "UPDATE work_locations SET missing_at = $1, listing_hash = NULL, listed_at = NULL
         WHERE id = $2",
        now,
        location_id
    )
    .execute(&mut **tx)
    .await?;
    // A missing location's tracks cannot be played, so progress on them
    // must not count as resumable.
    sqlx::query!(
        "UPDATE tracks SET missing_at = $1 WHERE location_id = $2 AND missing_at IS NULL",
        now,
        location_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn work_state(tx: &mut crate::Tx<'_>, work_id: i64) -> sqlx::Result<WorkState> {
    sqlx::query_as!(
        WorkState,
        r#"SELECT missing_at IS NOT NULL AS "missing!: bool",
                  EXISTS (SELECT 1 FROM work_locations
                          WHERE work_id = works.id AND missing_at IS NULL) AS "present!: bool"
           FROM works WHERE id = $1"#,
        work_id
    )
    .fetch_one(&mut **tx)
    .await
}

/// Sets or clears a work's missing time.
///
/// # Errors
/// Any database error.
pub async fn set_work_missing(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
    missing_at: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE works SET missing_at = $1 WHERE id = $2",
        missing_at,
        work_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The digest or partial-walk marker of every location that has one.
///
/// # Errors
/// Any database error.
pub async fn stored_digests(read: &crate::Pool, root_id: &str) -> sqlx::Result<Vec<(i64, String)>> {
    Ok(sqlx::query!(
        r#"SELECT id AS "id!", listing_hash AS "hash!" FROM work_locations
           WHERE root_id = $1 AND listing_hash IS NOT NULL"#,
        root_id
    )
    .fetch_all(read)
    .await?
    .into_iter()
    .map(|r| (r.id, r.hash))
    .collect())
}

/// # Errors
/// Any database error.
pub async fn location_tracks(read: &crate::Pool, location_id: i64) -> sqlx::Result<Vec<TrackRow>> {
    sqlx::query_as!(
        TrackRow,
        r#"SELECT id AS "id!", rel_path, size, mtime, missing_at IS NOT NULL AS "missing!: bool",
                  probe IS NOT NULL AS "probed!: bool"
           FROM tracks WHERE location_id = $1"#,
        location_id
    )
    .fetch_all(read)
    .await
}

/// The work's `extra` JSON.
///
/// # Errors
/// Any database error, or no such work.
pub async fn work_extra(read: &crate::Pool, work_id: i64) -> sqlx::Result<String> {
    sqlx::query_scalar!("SELECT extra FROM works WHERE id = $1", work_id)
        .fetch_one(read)
        .await
}

/// A file whose size or time changed. Earlier probe results and caches no
/// longer apply, but an imported duration stays as a hint.
///
/// # Errors
/// Any database error.
pub async fn update_changed_track(
    tx: &mut crate::Tx<'_>,
    track_id: i64,
    file: ListedFile<'_>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE tracks SET size = $1, mtime = $2, display_path = $3, sort_key = $4,
             kind = $5, probe = NULL, missing_at = NULL,
             duration_ms = CASE WHEN duration_src = 'imported' THEN duration_ms END,
             duration_src = CASE WHEN duration_src = 'imported' THEN duration_src END
         WHERE id = $6",
        file.size,
        file.mtime,
        file.display,
        file.sort_key,
        file.kind,
        track_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn restore_track(tx: &mut crate::Tx<'_>, track_id: i64) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE tracks SET missing_at = NULL WHERE id = $1",
        track_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn insert_track(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
    location_id: i64,
    rel_path: &[u8],
    file: ListedFile<'_>,
    imported_duration_ms: Option<i64>,
) -> sqlx::Result<i64> {
    let duration_src = imported_duration_ms.map(|_| "imported");
    sqlx::query_scalar!(
        r#"INSERT INTO tracks (work_id, location_id, rel_path, display_path, sort_key,
                               kind, size, mtime, duration_ms, duration_src)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id AS "id!""#,
        work_id,
        location_id,
        rel_path,
        file.display,
        file.sort_key,
        file.kind,
        file.size,
        file.mtime,
        imported_duration_ms,
        duration_src
    )
    .fetch_one(&mut **tx)
    .await
}

/// # Errors
/// Any database error.
pub async fn mark_track_missing(
    tx: &mut crate::Tx<'_>,
    track_id: i64,
    now: i64,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE tracks SET missing_at = $1 WHERE id = $2",
        now,
        track_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Records a full walk's time and digest. A partial walk has no time and
/// keeps a pending re-probe's NULL or uses an empty-string marker.
/// Only a complete listing permits progress matching.
///
/// # Errors
/// Any database error.
pub async fn set_listed(
    tx: &mut crate::Tx<'_>,
    location_id: i64,
    now: Option<i64>,
    digest: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE work_locations SET listed_at = $1, listing_hash = $2 WHERE id = $3",
        now,
        digest,
        location_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Every copy of every file of a work.
///
/// # Errors
/// Any database error.
pub async fn work_copies(tx: &mut crate::Tx<'_>, work_id: i64) -> sqlx::Result<Vec<CopyRow>> {
    sqlx::query_as!(
        CopyRow,
        r#"SELECT t.id AS "id!", t.location_id, l.root_id, t.rel_path, t.size,
                  t.missing_at IS NOT NULL AS "missing!: bool", t.duplicate_of
           FROM tracks t JOIN work_locations l ON l.id = t.location_id
           WHERE t.work_id = $1"#,
        work_id
    )
    .fetch_all(&mut **tx)
    .await
}

/// # Errors
/// Any database error.
pub async fn set_duplicate_of(
    tx: &mut crate::Tx<'_>,
    track_id: i64,
    kept: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE tracks SET duplicate_of = $1 WHERE id = $2",
        kept,
        track_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Moves play progress on a hidden copy to the copy that is shown.
///
/// # Errors
/// Any database error.
pub async fn move_progress(tx: &mut crate::Tx<'_>, from: i64, to: i64) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE play_progress SET track_id = $1 WHERE track_id = $2",
        to,
        from
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// # Errors
/// Any database error.
pub async fn pending_imports(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
) -> sqlx::Result<Vec<PendingRow>> {
    sqlx::query_as!(
        PendingRow,
        "SELECT user_id, source FROM import_pending WHERE work_id = $1 AND state = 'pending'",
        work_id
    )
    .fetch_all(&mut **tx)
    .await
}

/// Present locations of the work that still need a complete listing, in any root.
///
/// # Errors
/// Any database error.
pub async fn unlisted_locations(tx: &mut crate::Tx<'_>, work_id: i64) -> sqlx::Result<i64> {
    sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "n!: i64" FROM work_locations
           WHERE work_id = $1 AND missing_at IS NULL AND listed_at IS NULL"#,
        work_id
    )
    .fetch_one(&mut **tx)
    .await
}

/// The track of the user's progress on the work: `None` without progress,
/// `Some(None)` for progress that has no track yet.
///
/// # Errors
/// Any database error.
pub async fn progress_track(
    tx: &mut crate::Tx<'_>,
    user_id: i64,
    work_id: i64,
) -> sqlx::Result<Option<Option<i64>>> {
    sqlx::query_scalar!(
        "SELECT track_id FROM play_progress WHERE user_id = $1 AND work_id = $2",
        user_id,
        work_id
    )
    .fetch_optional(&mut **tx)
    .await
}

/// Present, shown tracks of the work at `display_path`.
///
/// # Errors
/// Any database error.
pub async fn tracks_at(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
    display_path: &str,
) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM tracks
           WHERE work_id = $1 AND display_path = $2
             AND missing_at IS NULL AND duplicate_of IS NULL"#,
        work_id,
        display_path
    )
    .fetch_all(&mut **tx)
    .await
}

/// Puts a matched track on progress that has none yet.
///
/// # Errors
/// Any database error.
pub async fn set_progress_track(
    tx: &mut crate::Tx<'_>,
    user_id: i64,
    work_id: i64,
    track_id: i64,
    group_path: &str,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE play_progress SET track_id = $1, group_path = $2
         WHERE user_id = $3 AND work_id = $4 AND track_id IS NULL",
        track_id,
        group_path,
        user_id,
        work_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Works currently marked missing, using partial index `works_missing_id`.
///
/// # Errors
/// Any database error.
pub async fn missing_work_ids(read: &crate::Pool) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar!(r#"SELECT id AS "id!" FROM works WHERE missing_at IS NOT NULL"#)
        .fetch_all(read)
        .await
}

/// Locations in `root_id` that already have a complete listing timestamp.
///
/// # Errors
/// Any database error.
pub async fn listed_locations(read: &crate::Pool, root_id: &str) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM work_locations WHERE root_id = $1 AND listed_at IS NOT NULL"#,
        root_id
    )
    .fetch_all(read)
    .await
}

/// Inserts a batch of new tracks in one statement per chunk, returning their
/// IDs in input order.
///
/// # Errors
/// Any database error.
pub async fn insert_tracks_batch(
    tx: &mut crate::Tx<'_>,
    work_id: i64,
    location_id: i64,
    tracks: &[NewTrack<'_>],
) -> sqlx::Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(tracks.len());
    // 10 bound parameters per row; 500 rows = 5000 binds, well within limits.
    for chunk in tracks.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::Database>::new(
            "INSERT INTO tracks (work_id, location_id, rel_path, display_path, sort_key,
                                 kind, size, mtime, duration_ms, duration_src) ",
        );
        qb.push_values(chunk, |mut b, item| {
            let duration_src = item.imported_duration_ms.map(|_| "imported");
            b.push_bind(work_id)
                .push_bind(location_id)
                .push_bind(item.rel_path)
                .push_bind(item.file.display)
                .push_bind(item.file.sort_key)
                .push_bind(item.file.kind)
                .push_bind(item.file.size)
                .push_bind(item.file.mtime)
                .push_bind(item.imported_duration_ms)
                .push_bind(duration_src);
        });
        qb.push(" RETURNING id");
        let chunk_ids: Vec<i64> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        ids.extend(chunk_ids);
    }
    Ok(ids)
}

/// Updates `listed_at` for a batch of unchanged locations whose digest did not
/// change.
///
/// # Errors
/// Any database error.
pub async fn touch_listed_batch(
    tx: &mut crate::Tx<'_>,
    location_ids: &[i64],
    now: i64,
) -> sqlx::Result<()> {
    for chunk in location_ids.chunks(500) {
        let mut qb =
            sqlx::QueryBuilder::<crate::Database>::new("UPDATE work_locations SET listed_at = ");
        qb.push_bind(now);
        qb.push(" WHERE id IN (");
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

/// Works that have more than one location or at least one track currently
/// marked as a duplicate. A single-location work with no `duplicate_of` links
/// has unique `(location_id, rel_path)` tracks and needs no deduplication pass.
///
/// # Errors
/// Any database error.
pub async fn works_needing_dedupe(read: &crate::Pool) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar!(
        r#"SELECT work_id AS "work_id!: i64" FROM (
               SELECT work_id FROM work_locations GROUP BY work_id HAVING COUNT(*) > 1
               UNION
               SELECT work_id FROM tracks WHERE duplicate_of IS NOT NULL
           ) AS d"#
    )
    .fetch_all(read)
    .await
}

/// Distinct work IDs that currently have pending imported progress rows.
///
/// # Errors
/// Any database error.
pub async fn works_with_pending_imports(read: &crate::Pool) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar!(
        r#"SELECT DISTINCT work_id AS "work_id!: i64" FROM import_pending WHERE state = 'pending'"#
    )
    .fetch_all(read)
    .await
}

/// Looks up existing work IDs for a batch of codes in one query per chunk.
///
/// # Errors
/// Any database error.
pub async fn works_by_codes(
    tx: &mut crate::Tx<'_>,
    codes: &[&str],
) -> sqlx::Result<Vec<(String, i64)>> {
    let mut out = Vec::new();
    for chunk in codes.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::Database>::new(
            "SELECT code, id FROM works WHERE code IN (",
        );
        let mut sep = qb.separated(", ");
        for code in chunk {
            sep.push_bind(*code);
        }
        sep.push_unseparated(")");
        let rows: Vec<(String, i64)> = qb.build_query_as().fetch_all(&mut **tx).await?;
        out.extend(rows);
    }
    Ok(out)
}

/// Inserts a batch of new works in one statement per chunk, returning their
/// IDs in input order.
///
/// # Errors
/// Any database error.
pub async fn insert_works_batch(
    tx: &mut crate::Tx<'_>,
    works: &[(&str, &str)],
    now: i64,
) -> sqlx::Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(works.len());
    for chunk in works.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::Database>::new(
            "INSERT INTO works (code, title, metadata_src, created_at, updated_at) ",
        );
        qb.push_values(chunk, |mut b, &(code, title)| {
            b.push_bind(code)
                .push_bind(title)
                .push_bind("none")
                .push_bind(now)
                .push_bind(now);
        });
        qb.push(" RETURNING id");
        let chunk_ids: Vec<i64> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        ids.extend(chunk_ids);
    }
    Ok(ids)
}

/// Inserts a batch of new locations in one statement per chunk, returning
/// their IDs in input order.
///
/// # Errors
/// Any database error.
pub async fn insert_locations_batch(
    tx: &mut crate::Tx<'_>,
    locs: &[NewLocation<'_>],
) -> sqlx::Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(locs.len());
    for chunk in locs.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::Database>::new(
            "INSERT INTO work_locations (work_id, root_id, rel_path, display_path) ",
        );
        qb.push_values(chunk, |mut b, loc| {
            b.push_bind(loc.work_id)
                .push_bind(loc.root_id)
                .push_bind(loc.rel_path)
                .push_bind(loc.display);
        });
        qb.push(" RETURNING id");
        let chunk_ids: Vec<i64> = qb.build_query_scalar().fetch_all(&mut **tx).await?;
        ids.extend(chunk_ids);
    }
    Ok(ids)
}

#[derive(sqlx::FromRow)]
struct LocationTrackQueryRow {
    location_id: i64,
    id: i64,
    rel_path: Vec<u8>,
    size: Option<i64>,
    mtime: Option<i64>,
    missing: bool,
    probed: bool,
}

/// Loads existing tracks for a batch of locations in one query per chunk.
///
/// # Errors
/// Any database error.
pub async fn locations_tracks_batch(
    read: &crate::Pool,
    location_ids: &[i64],
) -> sqlx::Result<Vec<LocationTrackRow>> {
    let mut out = Vec::new();
    for chunk in location_ids.chunks(500) {
        let mut qb = sqlx::QueryBuilder::<crate::Database>::new(
            "SELECT location_id, id, rel_path, size, mtime,
                    missing_at IS NOT NULL AS missing, probe IS NOT NULL AS probed
             FROM tracks WHERE location_id IN (",
        );
        let mut sep = qb.separated(", ");
        for id in chunk {
            sep.push_bind(*id);
        }
        sep.push_unseparated(")");
        let rows: Vec<LocationTrackQueryRow> = qb.build_query_as().fetch_all(read).await?;
        out.extend(rows.into_iter().map(|r| LocationTrackRow {
            location_id: r.location_id,
            track: TrackRow {
                id: r.id,
                rel_path: r.rel_path,
                size: r.size,
                mtime: r.mtime,
                missing: r.missing,
                probed: r.probed,
            },
        }));
    }
    Ok(out)
}

/// # Errors
/// Any database error.
pub async fn set_pending_state(
    tx: &mut crate::Tx<'_>,
    user_id: i64,
    work_id: i64,
    state: &str,
) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE import_pending SET state = $1 WHERE user_id = $2 AND work_id = $3",
        state,
        user_id,
        work_id
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}
