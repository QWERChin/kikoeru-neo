use neo_core::db::works::*;
use sqlx::{FromRow, QueryBuilder};

use neo_core::{
    dto::{CircleRef, Id, SafeInteger, WorkSummary},
    progress::ProgressRow,
};

#[derive(FromRow)]
struct Row {
    id: i64,
    code: String,
    title: String,
    circle_id: Option<i64>,
    circle_name: Option<String>,
    release_date: Option<String>,
    nsfw: bool,
    rate_average: Option<f64>,
    rate_count: Option<i64>,
    has_cover: bool,
    cover_version: i64,
    missing: bool,
    favorite: bool,
    has_progress: bool,
    track_id: Option<i64>,
    position_ms: Option<i64>,
    finished_at: Option<i64>,
    replaying: Option<bool>,
    track_duration_ms: Option<i64>,
    track_present: bool,
    group_path: Option<String>,
    my_rating: Option<i64>,
}

impl Row {
    fn into_dto(self) -> Result<WorkSummary, &'static str> {
        let circle = match (self.circle_id, self.circle_name) {
            (Some(id), Some(name)) => Some(CircleRef {
                id: Id::try_from(id)?,
                name,
            }),
            _ => None,
        };
        let progress = if self.has_progress {
            Some(
                ProgressRow {
                    track_id: self.track_id,
                    position_ms: self.position_ms.unwrap_or(0),
                    finished_at: self.finished_at,
                    replaying: self.replaying.unwrap_or(false),
                    track_duration_ms: self.track_duration_ms,
                    track_present: self.track_present,
                    group_path: self.group_path,
                }
                .to_dto()?,
            )
        } else {
            None
        };
        Ok(WorkSummary {
            id: Id::try_from(self.id)?,
            code: self.code,
            title: self.title,
            circle,
            release_date: self.release_date,
            nsfw: self.nsfw,
            rate_average: self.rate_average,
            rate_count: self
                .rate_count
                .map(u32::try_from)
                .transpose()
                .map_err(|_| "rate_count is out of range")?,
            has_cover: self.has_cover,
            cover_version: SafeInteger::try_from(self.cover_version)?,
            missing: self.missing,
            favorite: self.favorite,
            progress,
            my_rating: self
                .my_rating
                .map(u8::try_from)
                .transpose()
                .map_err(|_| "my_rating is out of range")?,
        })
    }
}

/// Turns a search text into a LIKE pattern that matches it literally.
fn like_pattern(q: &str) -> String {
    let mut pattern = String::with_capacity(q.len() + 2);
    pattern.push('%');
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

fn has_work_filters(f: &Filter) -> bool {
    f.q.is_some() || f.tag.is_some() || f.circle.is_some() || f.va.is_some() || f.root.is_some()
}

/// Joins for selective filters whose primary key is `(work_id, ...)` and
/// whose secondary index is `(facet_id, work_id)`, so each matches at most
/// one row per work and drives selective lookups directly from the index.
fn push_filter_joins(sql: &mut QueryBuilder<crate::Database>, filter: &Filter) {
    if let Some(tag) = filter.tag {
        sql.push(" JOIN work_tags ft ON ft.work_id = w.id AND ft.tag_id = ");
        sql.push_bind(tag);
    }
    if let Some(va) = &filter.va {
        sql.push(" JOIN work_vas fv ON fv.work_id = w.id AND fv.va_id = ");
        sql.push_bind(va.clone());
    }
}

/// The WHERE clause shared by the page and its count.
fn push_where(sql: &mut QueryBuilder<crate::Database>, query: &ListQuery, root_via_exists: bool) {
    let f = &query.filter;
    match query.scope {
        Scope::Library => {
            if f.include_missing {
                sql.push(" WHERE 1 = 1");
            } else {
                // Keep `w.missing_at IS NULL` directly in WHERE so partial
                // indexes on active works match on both SQLite and PostgreSQL.
                sql.push(" WHERE w.missing_at IS NULL");
            }
        }
        Scope::Favorites => {
            sql.push(" WHERE scope_f.user_id = ");
            sql.push_bind(query.user_id);
        }
        Scope::History => {
            sql.push(" WHERE p.user_id = ");
            sql.push_bind(query.user_id);
        }
        Scope::Reviews => {
            sql.push(" WHERE scope_r.user_id = ");
            sql.push_bind(query.user_id);
        }
    }
    if let Some(circle) = f.circle {
        sql.push(" AND w.circle_id = ");
        sql.push_bind(circle);
    }
    if let Some(root) = &f.root {
        // For sorted library pages with no other selective filter, EXISTS lets
        // the planner stream `works_active_*` in order and stop at LIMIT using
        // covering index `work_locations_root_missing` with zero sort. For
        // counts and selective filters, IN scans only that root's locations.
        if root_via_exists {
            sql.push(
                " AND EXISTS (SELECT 1 FROM work_locations fl
                              WHERE fl.work_id = w.id AND fl.root_id = ",
            );
            sql.push_bind(root.clone());
            sql.push(" AND fl.missing_at IS NULL)");
        } else {
            sql.push(
                " AND w.id IN (SELECT fl.work_id FROM work_locations fl
                               WHERE fl.root_id = ",
            );
            sql.push_bind(root.clone());
            sql.push(" AND fl.missing_at IS NULL)");
        }
    }
    if let Some(q) = &f.q {
        // SQLite's LIKE ignores ASCII case and PostgreSQL's does not, so
        // the columns go through lower(), which folds only ASCII on both
        // (SQLite's lower() and PostgreSQL's under COLLATE "C"). The search
        // text is folded the same way here: lower($n) would use
        // PostgreSQL's default collation, which may fold other letters too.
        // Evaluating circles and vas via non-correlated IN subqueries runs
        // LIKE once per distinct circle/VA instead of once per work.
        let pattern = like_pattern(q).to_ascii_lowercase();
        sql.push(" AND (lower(w.code) LIKE ");
        sql.push_bind(pattern.clone());
        sql.push(" ESCAPE '\\' OR lower(w.title) LIKE ");
        sql.push_bind(pattern.clone());
        sql.push(" ESCAPE '\\' OR w.circle_id IN (SELECT id FROM circles WHERE lower(name) LIKE ");
        sql.push_bind(pattern.clone());
        sql.push(
            " ESCAPE '\\') OR w.id IN (SELECT qv.work_id FROM work_vas qv
                                       WHERE qv.va_id IN (SELECT qa.id FROM vas qa WHERE lower(qa.name) LIKE ",
        );
        sql.push_bind(pattern);
        sql.push(" ESCAPE '\\')))");
    }
}

/// How many works the query matches, for the page's `total`.
pub async fn count(
    read: impl sqlx::Executor<'_, Database = crate::Database>,
    query: &ListQuery,
) -> sqlx::Result<i64> {
    // Favorites, history, and reviews reference `works(id) ON DELETE CASCADE`,
    // so an unfiltered count touches only the user's own index.
    if !has_work_filters(&query.filter) {
        match query.scope {
            Scope::Favorites => {
                return sqlx::query_scalar!(
                    r#"SELECT COUNT(*) AS "n!: i64" FROM favorites WHERE user_id = $1"#,
                    query.user_id
                )
                .fetch_one(read)
                .await;
            }
            Scope::History => {
                return sqlx::query_scalar!(
                    r#"SELECT COUNT(*) AS "n!: i64" FROM play_progress WHERE user_id = $1"#,
                    query.user_id
                )
                .fetch_one(read)
                .await;
            }
            Scope::Reviews => {
                return sqlx::query_scalar!(
                    r#"SELECT COUNT(*) AS "n!: i64" FROM reviews WHERE user_id = $1"#,
                    query.user_id
                )
                .fetch_one(read)
                .await;
            }
            Scope::Library => {}
        }
    }
    let mut sql = match query.scope {
        Scope::Library => QueryBuilder::<crate::Database>::new("SELECT count(*) FROM works w"),
        Scope::Favorites => QueryBuilder::<crate::Database>::new(
            "SELECT count(*) FROM favorites scope_f JOIN works w ON w.id = scope_f.work_id",
        ),
        Scope::History => QueryBuilder::<crate::Database>::new(
            "SELECT count(*) FROM play_progress p JOIN works w ON w.id = p.work_id",
        ),
        Scope::Reviews => QueryBuilder::<crate::Database>::new(
            "SELECT count(*) FROM reviews scope_r JOIN works w ON w.id = scope_r.work_id",
        ),
    };
    push_filter_joins(&mut sql, &query.filter);
    push_where(&mut sql, query, false);
    sql.build_query_scalar().fetch_one(read).await
}

/// Joins `rr.rnd`, a 32-bit hash of each work ID mixed with the seed, for
/// `Sort::Random`. It is the integer hash `x = ((x >> 16) ^ x) * 0x45d9f3b`
/// applied twice, written with `|`, `&` and `-` because SQLite has no XOR.
/// Each round is its own derived table so the expression never repeats.
/// Products stay below 2^59, inside SQLite's integer range.
fn push_random_join(sql: &mut QueryBuilder<crate::Database>, seed: u32) {
    const ROUND: &str =
        "SELECT rid, ((((x >> 16) | x) - ((x >> 16) & x)) * 73244475) & 4294967295 AS x FROM ";
    sql.push(" JOIN (SELECT rid, ((x >> 16) | x) - ((x >> 16) & x) AS rnd FROM (");
    sql.push(ROUND);
    sql.push("(");
    sql.push(ROUND);
    sql.push("(SELECT id AS rid, ((id & 4294967295) | ");
    sql.push_bind(i64::from(seed));
    sql.push(") - ((id & 4294967295) & ");
    sql.push_bind(i64::from(seed));
    // PostgreSQL before 16 needs a name for every subquery in FROM.
    sql.push(") AS x FROM works) AS h0) AS h1) AS h2) rr ON rr.rid = w.id ");
}

fn push_order(sql: &mut QueryBuilder<crate::Database>, query: &ListQuery) {
    // The direction cannot be a bound parameter. It comes from the `Order`
    // enum, never from the request text.
    let dir = query.order.sql();
    match query.scope {
        Scope::Favorites => {
            sql.push(" ORDER BY scope_f.created_at DESC, scope_f.work_id DESC");
            return;
        }
        Scope::History => {
            sql.push(" ORDER BY p.updated_at DESC, p.work_id DESC");
            return;
        }
        // Imported reviews may have no time and go last.
        Scope::Reviews => {
            sql.push(" ORDER BY scope_r.updated_at DESC NULLS LAST, scope_r.work_id DESC");
            return;
        }
        Scope::Library => {}
    }
    match query.sort {
        Sort::Added => {
            sql.push(format!(" ORDER BY w.created_at {dir}, w.id {dir}"));
        }
        // Works without the value sort last in both directions; NULLS LAST
        // matches `works_active_release` / `works_active_rating` directly.
        Sort::Release => {
            sql.push(format!(
                " ORDER BY w.release_date {dir} NULLS LAST, w.id {dir}"
            ));
        }
        Sort::Rating => {
            sql.push(format!(
                " ORDER BY w.rate_average {dir} NULLS LAST, w.id {dir}"
            ));
        }
        Sort::Random { .. } => {
            sql.push(" ORDER BY rr.rnd, w.id");
        }
    }
}

/// The `WorkSummary` columns for one user and scope, ending after all joins
/// so the caller adds the WHERE clause.
fn summary_select(
    scope: Scope,
    user_id: i64,
    filter: &Filter,
    random_seed: Option<u32>,
) -> QueryBuilder<crate::Database> {
    let mut sql = QueryBuilder::<crate::Database>::new(
        "SELECT w.id, w.code, w.title, w.circle_id, c.name AS circle_name,
                w.release_date, w.nsfw, w.rate_average, w.rate_count,
                w.cover_src <> 'none' AS has_cover, w.cover_version,
                w.missing_at IS NOT NULL AS missing, ",
    );
    match scope {
        Scope::Favorites => {
            sql.push("TRUE AS favorite, ");
        }
        _ => {
            sql.push("EXISTS (SELECT 1 FROM favorites f WHERE f.user_id = ");
            sql.push_bind(user_id);
            sql.push(" AND f.work_id = w.id) AS favorite, ");
        }
    }
    match scope {
        Scope::Reviews => {
            sql.push("scope_r.rating AS my_rating, ");
        }
        _ => {
            sql.push("(SELECT r.rating FROM reviews r WHERE r.user_id = ");
            sql.push_bind(user_id);
            sql.push(" AND r.work_id = w.id) AS my_rating, ");
        }
    }
    match scope {
        Scope::History => {
            sql.push("TRUE AS has_progress, ");
        }
        _ => {
            sql.push("p.work_id IS NOT NULL AS has_progress, ");
        }
    }
    sql.push(
        "p.track_id, p.position_ms, p.finished_at, p.replaying, p.group_path,
         t.duration_ms AS track_duration_ms,
         (t.id IS NOT NULL AND t.missing_at IS NULL) AS track_present ",
    );
    match scope {
        Scope::Library => {
            sql.push("FROM works w ");
        }
        Scope::Favorites => {
            sql.push("FROM favorites scope_f JOIN works w ON w.id = scope_f.work_id ");
        }
        Scope::History => {
            sql.push("FROM play_progress p JOIN works w ON w.id = p.work_id ");
        }
        Scope::Reviews => {
            sql.push("FROM reviews scope_r JOIN works w ON w.id = scope_r.work_id ");
        }
    }
    push_filter_joins(&mut sql, filter);
    if let Some(seed) = random_seed {
        push_random_join(&mut sql, seed);
    }
    sql.push("LEFT JOIN circles c ON c.id = w.circle_id ");
    if scope != Scope::History {
        sql.push("LEFT JOIN play_progress p ON p.user_id = ");
        sql.push_bind(user_id);
        sql.push(" AND p.work_id = w.id ");
    }
    sql.push("LEFT JOIN tracks t ON t.id = p.track_id ");
    sql
}

/// One work as the list shows it, missing or not.
pub async fn summary(
    read: impl sqlx::Executor<'_, Database = crate::Database>,
    user_id: i64,
    work_id: i64,
) -> Result<Option<WorkSummary>, ListError> {
    let empty = Filter::default();
    let mut sql = summary_select(Scope::Library, user_id, &empty, None);
    sql.push("WHERE w.id = ");
    sql.push_bind(work_id);
    let row: Option<Row> = sql.build_query_as().fetch_optional(read).await?;
    row.map(|row| {
        row.into_dto().map_err(|reason| ListError::InvalidRow {
            id: work_id,
            reason,
        })
    })
    .transpose()
}

#[cfg(feature = "testing")]
tokio::task_local! {
    /// Pauses `works::page` between `list` and `count` so tests can commit
    /// concurrent writes and verify both queries observe one read snapshot.
    pub static AFTER_LIST: std::sync::Arc<tokio::sync::Barrier>;
}

pub async fn list(
    read: impl sqlx::Executor<'_, Database = crate::Database>,
    query: &ListQuery,
) -> Result<Vec<WorkSummary>, ListError> {
    let random_seed = match (query.scope, query.sort) {
        (Scope::Library, Sort::Random { seed }) => Some(seed),
        _ => None,
    };
    let root_via_exists = query.scope == Scope::Library
        && !query.filter.include_missing
        && query.filter.tag.is_none()
        && query.filter.va.is_none()
        && query.filter.circle.is_none()
        && query.filter.q.is_none()
        && random_seed.is_none();
    let mut sql = summary_select(query.scope, query.user_id, &query.filter, random_seed);
    push_where(&mut sql, query, root_via_exists);
    push_order(&mut sql, query);
    sql.push(" LIMIT ");
    sql.push_bind(i64::from(query.limit));
    sql.push(" OFFSET ");
    sql.push_bind(i64::try_from(query.offset).unwrap_or(i64::MAX));
    let rows: Vec<Row> = sql.build_query_as().fetch_all(read).await?;
    rows.into_iter()
        .map(|row| {
            let id = row.id;
            row.into_dto()
                .map_err(|reason| ListError::InvalidRow { id, reason })
        })
        .collect()
}

/// Fetches one page of works and the matching total inside a single read
/// transaction so both queries observe the same snapshot. On page 1 with fewer
/// rows than `limit`, the count query is skipped because the page already
/// contains every matching work.
pub async fn page(
    pool: &crate::Pool,
    query: &ListQuery,
) -> Result<(Vec<WorkSummary>, i64), ListError> {
    let mut tx = pool.begin().await?;
    let items = list(&mut *tx, query).await?;
    #[cfg(feature = "testing")]
    if let Ok(barrier) = AFTER_LIST.try_with(std::sync::Arc::clone) {
        barrier.wait().await;
        barrier.wait().await;
    }
    let total = if query.offset == 0 && items.len() < query.limit as usize {
        i64::try_from(items.len()).unwrap_or(i64::MAX)
    } else {
        count(&mut *tx, query).await?
    };
    tx.commit().await?;
    Ok((items, total))
}

/// # Errors
/// Any database error.
pub async fn exists(pool: &crate::Pool, work_id: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (SELECT 1 FROM works WHERE id = $1) AS "e!: bool""#,
        work_id
    )
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_text_is_literal() {
        assert_eq!(like_pattern("a%b_c\\d"), "%a\\%b\\_c\\\\d%");
        assert_eq!(like_pattern("音声"), "%音声%");
    }
}
