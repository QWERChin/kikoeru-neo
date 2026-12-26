Component: storage backends

Lenses: correctness

Files in scope: crates/neo-storage/ (src including lib.rs `LocalStorage`,
local.rs, local_windows.rs, openlist.rs, webdav.rs, path.rs; tests including
proptest_bugs.rs), crates/webdav-client/ (src including client.rs, xml.rs;
tests including invariant_webdav_fixes.rs). The OpenList client itself is
pinned from https://github.com/chinrw/openlist-client by rev in the root
Cargo.toml; read its pinned source from an available Cargo cache only for
context. If it is not available, report that limitation rather than assuming
a local checkout.

Book chapters: storage.md, scanning.md (storage parts), testing.md
(storage coverage).

Look especially for: path joining and normalization that escapes the root,
double-encodes, accepts backslashes on remote UTF-8 backends (`remote_rel`
in `lib.rs`), or mismatches between backends (percent-encoding, trailing
slashes, Unicode NFC/NFD, Windows separators and drive letters in
local_windows.rs); `LocalStorage::walk_partial_blocking` in `local.rs`
breaking relative `openat` + `O_NOFOLLOW` containment, holding `O(width)`
instead of `O(depth)` open directory FDs on wide directories, or dropping
partial-walk errors; listing pagination that skips or repeats entries;
re-login and expired direct-link handling that loops or returns stale links;
upstream servers that ignore Range; error mapping that turns a transient
failure into "not found" (which the scanner may treat as deletion); WebDAV
PROPFIND XML parsing of real servers (namespaces, `href_target()` rejecting
query/fragment/backslash/scheme-relative smuggled hrefs, encoded names, and
XML nesting depth caps in `webdav-client/src/xml.rs`); symlink handling in
local storage.
