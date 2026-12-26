Component: frontend player and service worker

Lenses: correctness, contract

Files in scope: web/src/lib/player/ (all files including subtitle-float,
subtitle-pip, waveform, and tests), web/src/lib/invariant-fixes.test.ts,
web/src/service-worker/, web/src/lib/sw-update.ts,
web/src/routes/(fullscreen)/player/+page.svelte.

Book chapters: frontend.md, media.md (client side), contract.md (playback and
progress), testing.md (frontend unit tests).

Look especially for: player state machine bugs (track switch while a
prepare or load is pending, stale async results applied to the new track,
`Player.stop` failing to clear `#source` and pending seek/load flags so late
attach or `onWaiting` reuses signed-out media, `Player.onPlay` not guarded
while awaiting a new source or `#mediaPaused` out of sync on error/source
transitions, `Player.seekTo` accepting non-finite targets, play/pause races,
ended events firing twice, queue index off by one after reorder or removal);
HLS stall-probe timers staying armed after terminal error, or non-single-flight
`TrackLoader.#reloadWhenReachable` and `SubtitlePip.toggle`; progress
reporting that sends out-of-order or stale positions, fails to coalesce
consecutive same-work PUTs at the tail of `ProgressReporter.#queue`, flushes
PUT ahead of DELETE during `Player.clearProgress` (`report=false`), keeps
reporting after a clear, or loses the final position on page hide; resume
picking the wrong position or track; Media Session handlers bound to stale
state; HLS and Vidstack source switching that leaks media elements,
listeners, or object URLs; subtitle (ASS/VTT) timing and parsing errors
(`vtt.ts` must skip `NOTE`/`STYLE`/`REGION`/`WEBVTT` blocks even with
timestamp lines, keep prefix max-end / last-ended cue index caches accurate
in `activeCueIndex` and `floatLines`, and `SubtitleFloat` must end drag on
unmount); `waveform.ts` returning non-finite values from `foldPeaks` on empty
input or misaligning wide waveforms; loudness normalization and volume curves
applied twice; Svelte 5 rune misuse ($effect loops, $derived that captures
stale values, state mutated during render); service worker caching that
serves stale app shells after an update, caches authenticated or partial
(206) responses, or never evicts.
