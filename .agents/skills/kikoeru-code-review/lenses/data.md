# Lens: data

Active when the reviewed code touches migrations, SQL, the storage-layer
types, the database copy, legacy import, backups, or anything that deletes
or rewrites stored rows or files. Owns data safety on a real production
database: losing, corrupting, or silently rewriting what the user already
has.

The spec's rules to check against (`book/src/data-model.md`):

- Shared business SQL lives in `crates/neo-db/queries/` and compiles for
  SQLite and PostgreSQL against committed `.sqlx/` caches in both backend
  crates. Migrations, database copying, backend-specific statements and
  tests are exceptions documented in `book/src/data-model.md`. The two
  schemas (tables, columns, indexes including `0016_perf_indexes.sql`) must
  stay equivalent; every migration after 9 exists in both
  `migrations/sqlite/` and `migrations/postgres/` with the same number.
- Only portable SQL: `$1` placeholders, `TRUE`/`FALSE`, `IS NOT DISTINCT
  FROM` for nullable equality, `ON CONFLICT ... DO UPDATE`, `RETURNING`,
  SQL `lower()` on the searched column with ASCII-lowercased input from
  Rust (SQLite `LIKE` is case-insensitive for ASCII, PostgreSQL's is not).
  PostgreSQL text uses `COLLATE "C"` and forbids U+0000 NUL bytes, so API
  inputs persisted to `TEXT` columns must reject NUL via
  `neo_core::text::contains_nul`. The same statement must read the same
  Rust types on both.
- SQLite: one write connection, short write transactions, no network or
  ffmpeg work inside one. `retry_busy` wraps only whole, side-effect-free
  transactions.
- PostgreSQL stored-root mutations use `READ COMMITTED` before
  `pg_advisory_xact_lock`, bump `source_version` (invalidating derived
  media/analysis/listing state) on location change or root ID recreation,
  and clear `listed_at` alongside `listing_hash` on relocation, missing
  location, or partial walk. Works page list and count run in one shared
  read snapshot.
- A failed migration stops the server. The database copy writes everything
  in one transaction, preserves `progress_report_cursors`, checks row
  counts, and advances PostgreSQL sequences.

Hunt for:

1. A migration that cannot run on an existing production database (data
   that violates a new constraint, a rebuilt table that drops rows or
   foreign keys, a default that rewrites user data), or that leaves the two
   backends with different schemas, indexes, or semantics.
2. A query whose result differs between SQLite and PostgreSQL (NULL
   ordering, collation, integer division, boolean reads, `LIKE` case,
   `GROUP BY` leniency in SQLite, NUL acceptance in SQLite vs PG failure).
3. A delete or overwrite that a normal flow can trigger by mistake: a scan
   that marks or removes works after a partial failure, a metadata refresh
   that overwrites user edits, missing cleanup or dedupe that drops
   `play_progress` or leaves chained `tracks.duplicate_of` links, or an
   import or copy that drops rows, accepts out-of-range integers, or
   reassigns legacy data to the wrong work.
4. A read-modify-write or list+count read split across transactions, so
   concurrent writers lose an update or produce inconsistent page totals.
5. A backup that can capture an inconsistent database or replace the last
   good backup before the new one is complete.
