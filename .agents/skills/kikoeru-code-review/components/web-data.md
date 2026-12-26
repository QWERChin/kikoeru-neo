Component: frontend API layer, stores, and shared helpers

Lenses: correctness, contract, auth

Files in scope: web/src/lib/api/ (index, client, transport, query, sse,
media, download, errors, cover-cookie, and the mock files only where non-test
code depends on them), web/src/lib/stores/ (including optimistic.svelte.ts,
session.svelte.ts, favorites.svelte.ts, reviews.svelte.ts,
user-settings.svelte.ts, live-tasks.svelte.ts, task-activity.svelte.ts), and
the top-level helpers in web/src/lib/*.ts (search-state, search-input,
recent-searches, theme, accent, require-session, navigation, secure-context,
storage-error, debounce, format, cover-status, cover-color, list-picker,
metadata-form, metadata-proxy, password-form, review-form, track-tree),
web/src/lib/invariant-fixes.test.ts, web/src/lib/testing/prop.ts,
web/src/app.d.ts, and route loaders web/src/routes/+layout.ts,
web/src/routes/+page.ts, web/src/routes/(app)/+layout.ts,
web/src/routes/(fullscreen)/+layout.ts, web/src/routes/login/+page.ts.

Book chapters: frontend.md, contract.md, api.md, auth.md (client side).

Look especially for: out-of-order responses overwriting newer state (search
as you type, pagination, filters); `OptimisticStore`
(`stores/optimistic.svelte.ts`) monotonic settle-mark reconciliation or
pending-write gating bugs across grids and detail pages; caches, media
tokens, storage entries, or cover cookies not cleared immediately on
`Session.signIn`, logout, or account switch, so one user sees another user's
data; 401 handling that loops or drops the user's action; `sse.ts` dropping
CR-delimited events at EOF, `live-tasks.svelte.ts` leaking its SSE slot on
polling fallback, or `task-activity.svelte.ts` duplicating scans across
shifted pages and states; `user-settings.svelte.ts` losing `pageSize`
fallback after failed loads; request cancellation that leaves loading state
stuck; URL search-state round-trips that lose or corrupt filters (encoding,
arrays, defaults); localStorage values from older versions that crash
parsing; hand-written types that disagree with the generated ts-rs types;
`list-picker.ts` normalized caching / banded Levenshtein matching and
`track-tree.ts` folder `hasDownloads` precomputation bugs; debounce and
throttle helpers with wrong trailing-call semantics.
