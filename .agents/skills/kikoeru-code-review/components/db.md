Component: database layer and migrations

Lenses: correctness, data

Files in scope:
- crates/neo-core/src/db/ (storage-layer types and traits)
- crates/neo-core/migrations/sqlite/ and crates/neo-core/migrations/postgres/ (paired after 0009, through 0016_perf_indexes.sql)
- crates/neo-db/ (queries/, src/, tests/)
- crates/neo-db-sqlite/src, crates/neo-db-postgres/src, crates/neo-db-postgres/sqlx.toml
- crates/neo-server/tests/invariant_data_fixes.rs (cross-layer dual-DB regressions)

Book chapters: data-model.md (query layout, indexes, and database copying),
architecture.md and config.md (database selection). Operator steps for
`db copy` are in `docs/en/configuration.md`.

Look especially for: queries that return wrong rows (wrong JOIN, missing
WHERE, wrong GROUP BY, NULL handling, collation and case, LIKE escaping,
pagination with unstable ORDER BY, off-by-one offsets); SQLite and Postgres
versions of the same query that behave differently (including SQLite
`cache_size=-8192` / `temp_store=MEMORY` and NUL handling); transactions that
do not cover a read-modify-write or split `works::page` list and count across
snapshots (while keeping the partial-page-1 count-skip optimization);
PostgreSQL stored-root mutations missing `READ COMMITTED` before
`pg_advisory_xact_lock`, root relocation/recreation failing to bump
`source_version` or clear `listed_at` alongside `listing_hash`; missing
cleanup or dedupe leaving dangling `play_progress.track_id` or chained
`tracks.duplicate_of` links; migrations that lose data, cannot run on an
existing production database, or break schema/partial-index parity
(`0016_perf_indexes.sql`, checked by `pg_schema.rs`); the SQLite-to-Postgres
copy dropping rows, `progress_report_cursors`, or sequence advances; timestamp
and timezone handling; constraint violations a normal flow can hit.
