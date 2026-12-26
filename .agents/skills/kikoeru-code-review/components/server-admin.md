Component: server admin endpoints and background tasks

Lenses: correctness, auth, data

Files in scope (crates/neo-server/src/): http/roots.rs, http/tasks.rs,
http/edit.rs, http/metadata.rs, http/works.rs, http/library.rs,
http/admin.rs, http/server_settings.rs, tasks.rs, tasks/scan_queue.rs,
tasks/tests.rs, scan.rs, autoscan.rs, watch.rs, roots.rs,
roots/crash_tests.rs, and their tests in crates/neo-server/tests/
(tasks.rs, task_log.rs, api_task_admin.rs, api_roots.rs, api_root_media.rs,
api_scan.rs, api_edit.rs, api_metadata.rs, api_works.rs, api_library.rs,
api_detail.rs, api_tags.rs, api_remote.rs, api_webdav.rs, api_settings.rs,
password_cleanup.rs, invariant_concurrency_fixes.rs, invariant_data_fixes.rs,
proptest_bugs.rs, process_m4.rs, process_m6.rs).

Book chapters: scanning.md, contract.md (admin and task endpoints),
api.md, storage.md, data-model.md and testing.md.

Look especially for: task queue races (the same root scanned twice at once,
a cancel that arrives between states, tasks stuck in running after a crash
or restart, lost wake-ups); `tasks.rs` `LightQueue` worker pool bugs (missing
RAII `Drop` guards on worker panic or non-atomic `begin_shutdown` drains),
`scan_admission` / `ScanQueue` races emitting `queue_position: null` for
queued scans, `tasks::unstart`/finish dropping transient DB retries during
graceful shutdown, and PostgreSQL unknown-enqueue `pg_xact_status` settlement
before `submit` returns; autoscan and file watcher (`watch.rs`) scheduling
that drops changes on transient DB errors instead of retrying with backoff,
ignores shutdown cancellation, loops, or fires during a running scan;
`roots.rs` non-atomic address + `password_version` updates, password cleanup
touching files outside server ownership, or removing/editing/recreating a
root without bumping `source_version` or clearing `listed_at`; library
listing, search, sort, and filter endpoints splitting `works::page` list and
count across snapshots, returning wrong pages or counts, or accepting U+0000
NUL bytes; metadata edits that a later scan or refresh silently overwrites;
`missing/cleanup` failing to promote `play_progress` or flatten
`duplicate_of`; admin endpoints that accept input producing an inconsistent
database state.
