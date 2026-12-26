Component: desktop app

Lenses: correctness, auth, data

Files in scope: desktop/src-tauri/ (src including lib.rs, local.rs, lyrics.rs,
import.rs, roots.rs, tray.rs, config.rs, logs.rs, tools.rs, web.rs, smoke.rs,
spa_tests.rs; Cargo.toml, tauri.conf.json, tauri.bundle.conf.json,
capabilities/ including picker.json and lyrics.json, build.rs, Info.plist),
desktop/e2e/run.mjs, web/src/lib/desktop/, web/src/lib/components/desktop/,
web/src/routes/desktop/, web/src/routes/desktop-lyrics/, and the server side
of the shell in crates/neo-server/src/embed.rs with its test
crates/neo-server/tests/embed.rs.

Book chapters: desktop.md (architecture and packaging), config.md and
storage.md (local roots). Installation steps are in docs/en/desktop.md.

Look especially for: local mode in embed.rs (creating the local admin,
issuing a session token without a password, merging legacy data) doing
something the book does not intend; the embedded server's lifecycle (port
selection races, a second instance starting a second server on the same data
directory, server left running after the window or tray quits, startup failure
that leaves the window blank); IPC capability leakage between
`LOCAL_PERMISSIONS`, `REMOTE_PERMISSIONS` (remote origins must never receive
`core:window:allow-internal-toggle-maximize` or local-only commands),
`capabilities/picker.json`, and `capabilities/lyrics.json` (non-maximizable
lyrics overlay), which matters because the web view renders library metadata;
`validate_redirect_hop` in `lib.rs` failing to reject HTTPS-to-HTTP
downgrades, cross-host redirects, non-HTTP(S) schemes, userinfo, or loops;
`lyrics.rs` races (`ToggleState` must release `Lyrics.toggling` before
`open()` / `window.destroy()` to avoid OS event-loop deadlocks with
`on_destroyed()`, `active_window` authorization in `lyrics_lines` revoked
before mode-switch destroy, serialized `lines` store and `emit_to`);
`local.rs` `renew_script` origin guard (`location.origin` exact loopback
check) and `renew_daily` targeting only the active local player window;
`desktop/src-tauri/Cargo.toml` keeping its `sqlx` git pin aligned with root
`Cargo.toml`; local root picking and path handling on Windows and macOS (UNC
paths, drive letters, Unicode normalization, security-scoped bookmarks);
config files written non-atomically; the import flow from an existing server;
ffmpeg discovery and fallback; log file handling.
