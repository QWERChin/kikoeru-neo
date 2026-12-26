Component: library scanning and metadata

Lenses: correctness, data

Files in scope: crates/neo-scanner/ (src including metadata/proxy.rs and
metadata/store.rs, and tests including invariant_meta_fixes.rs,
invariant_tracks_fixes.rs, proptest_bugs.rs, partial_walk/, remote_scan/,
webdav_scan/, support/).

Book chapters: scanning.md, data-model.md (works, tracks, metadata),
storage.md (only how the scanner walks storage).

Look especially for: work-code (RJ/BJ/VJ and similar) matching that picks the
wrong work, misses a work, or matches two works to one folder; track
discovery that misorders tracks (natural sort), drops files, or treats
non-audio files as tracks; track IDs that change on a rescan with no real
change; partial-walk and empty-remote-root handling (a failed page or empty
remote root must not delete or mark data missing, partial walks keep `NULL`
`listing_hash` for pending re-probes and clear `listed_at`, missing locations
clear `listed_at`); batched DB writes or chunked track prefetches skipping
required reconciliation; `dedupe_work` failing to pick a deterministic
canonical winner across all missing/present masks (including all-missing) or
failing to promote `play_progress`; metadata fetchers (`dlsite.rs`,
`asmr_one.rs`, `hvdb.rs`) and shared HTTP client (`metadata/proxy.rs`
`PacedClient`) violating DLsite scheme/host/port redirect origin isolation,
missing `MAX_METADATA_BYTES` / `MAX_COVER_BYTES` streaming bounds, accepting
out-of-range `rate_count` or invalid IDs, merging sources in the wrong
priority, or overwriting user edits; `metadata/store.rs` (`CoverDirs`,
`WriterGate` writer draining on shutdown, `validate_cover_bytes` format, size,
dimension, and decode-memory limits for downloaded and folder covers, and
cooperative cancellation before DB/file commit); retry and rate-limit logic
that hammers or gives up early; non-UTF-8 and Unicode normalization issues in
names.
