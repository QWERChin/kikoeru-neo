Component: server startup, configuration, and backup

Lenses: correctness, data

Files in scope (crates/neo-server/src/): main.rs, cli.rs, serve.rs,
serve/killable.rs, config.rs, datadir.rs, logging.rs, backup.rs, and their
tests in crates/neo-server/tests/ (cli.rs, serve.rs, migrate.rs,
process_media_tools.rs, invariant_concurrency_fixes.rs,
invariant_sec_fixes.rs, process/, common/).

Book chapters: config.md, deployment.md, architecture.md,
allocator-sources.md.

Look especially for: config keys whose default, parsing, or precedence (file,
environment, CLI flags) differs from config.md; settings that are read once
at startup but the spec says can change at runtime, or the reverse; startup
that runs migrations or touches data before checks the spec requires (for
example refusing to start on a database with unknown migrations), or startup
ffmpeg/ffprobe advisory diagnostics (`process_media_tools.rs`) blocking
`/api/ready`; `DataDir::prepare` or `DataDir::clear_tmp` following symlinks
instead of refusing them via `O_NOFOLLOW` for `neo.sqlite3`, `cache`,
`cache/tmp`, and children; graceful `serve::stop` dropping in-flight writes,
failing to drain `CoverDirs` (`WriterGate`) or `queue_quietly` / `root_edits`
background tasks before closing DB and locks, leaving tasks in `running`, or
leaving child processes alive; backups that copy a SQLite database in an
inconsistent state, overwrite the previous good backup before the new one is
complete, or rotate the wrong files; data directory permission and layout
handling that breaks on an upgrade from an older layout; static-build
`jemalloc` feature wiring in `main.rs`; log rotation or filtering that loses
logs.
