//! The desktop lyrics window: two subtitle lines in a transparent window
//! that stays above other applications (book/src/desktop.md, "桌面歌词").
//! The page that plays sends the lines, and the window, a bundled page with
//! its own capability (capabilities/lyrics.json), shows them.

use std::sync::Mutex;

use neo_core::dto::{LyricsLines, MediaControl};
use tauri::{AppHandle, Emitter, Manager, Runtime, WebviewUrl, WebviewWindowBuilder};

/// The window's label, which capabilities/lyrics.json names.
pub const LABEL: &str = "lyrics";
/// The window's path in the bundled frontend.
const PAGE: &str = "desktop-lyrics";
const WIDTH: f64 = 960.0;
const HEIGHT: f64 = 160.0;
/// How far above the bottom of the screen the window opens, clear of the
/// Windows taskbar and the macOS Dock at their usual sizes.
const BOTTOM_GAP: f64 = 120.0;

/// The latest lines, so a window opened between two changes starts with
/// them. A new window always starts unlocked.
#[derive(Default)]
pub struct Lyrics {
    lines: Mutex<Option<LyricsLines>>,
    /// Held from looking the window up until it is created or destroyed.
    /// Tauri registers the label only once the window exists, so two quick
    /// toggles could otherwise each create one.
    toggling: Mutex<()>,
}

fn open<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let mut builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App(PAGE.into()))
        .title("kikoeru-neo 桌面歌词")
        .inner_size(WIDTH, HEIGHT)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        // The page is bundled and has nothing to link to.
        .on_navigation(|url| url.scheme() == "tauri" || url.host_str() == Some("tauri.localhost"));
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
        let origin = monitor.position().to_logical::<f64>(monitor.scale_factor());
        builder = builder.position(
            origin.x + (size.width - WIDTH) / 2.0,
            origin.y + size.height - HEIGHT - BOTTOM_GAP,
        );
    }
    builder
        .build()
        .map_err(|e| format!("无法打开桌面歌词：{e}"))?;
    Ok(())
}

/// Drops the latest lines when the page that sent them goes away, so a
/// window opened from the picker does not show a track nobody plays.
pub fn forget<R: Runtime>(app: &AppHandle<R>) {
    *app.state::<Lyrics>()
        .lines
        .lock()
        .expect("lyrics mutex poisoned") = None;
}

/// Opens the window, or closes it when it is open.
pub fn toggle<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let lyrics = app.state::<Lyrics>();
    let _toggling = lyrics.toggling.lock().expect("lyrics mutex poisoned");
    match app.get_webview_window(LABEL) {
        Some(window) => window
            .destroy()
            .map_err(|e| format!("无法关闭桌面歌词：{e}")),
        None => open(app),
    }
}

/// Lets clicks through the window, or takes them again. A locked window
/// cannot be clicked, so only the tray unlocks it.
pub fn lock<R: Runtime>(app: &AppHandle<R>, locked: bool) -> Result<(), String> {
    let Some(window) = app.get_webview_window(LABEL) else {
        return Ok(());
    };
    window
        .set_ignore_cursor_events(locked)
        .map_err(|e| format!("无法锁定桌面歌词：{e}"))?;
    let _ = app.emit_to(LABEL, "lyrics-locked", locked);
    Ok(())
}

// Async, like every path that opens the window: on Windows, creating a
// webview from a synchronous command or the event loop's own handlers
// deadlocks.
#[tauri::command]
pub async fn lyrics_toggle(app: AppHandle) -> Result<(), String> {
    toggle(&app)
}

#[tauri::command]
pub fn lyrics_lines<R: Runtime>(app: AppHandle<R>, lines: LyricsLines) {
    *app.state::<Lyrics>()
        .lines
        .lock()
        .expect("lyrics mutex poisoned") = Some(lines.clone());
    let _ = app.emit_to(LABEL, "lyrics-lines", lines);
}

/// What the window shows when it opens.
#[tauri::command]
pub fn lyrics_now<R: Runtime>(app: AppHandle<R>) -> Option<LyricsLines> {
    app.state::<Lyrics>()
        .lines
        .lock()
        .expect("lyrics mutex poisoned")
        .clone()
}

#[tauri::command]
pub fn lyrics_lock(app: AppHandle, locked: bool) -> Result<(), String> {
    lock(&app, locked)
}

/// The window's playback buttons, which reach the page like the tray's.
#[tauri::command]
pub fn lyrics_control(app: AppHandle, action: MediaControl) {
    crate::tray::control(&app, action);
}

#[cfg(test)]
mod proptest_bugs {
    use super::*;
    use proptest::prelude::*;
    use std::{
        sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tauri::test::{mock_builder, mock_context, noop_assets};

    fn prop_config(cases: u32) -> ProptestConfig {
        ProptestConfig {
            cases,
            failure_persistence: None,
            ..ProptestConfig::default()
        }
    }

    fn lines_strategy() -> impl Strategy<Value = LyricsLines> {
        (
            prop::option::of("[a-zA-Z0-9 _-]{0,24}"),
            any::<bool>(),
            prop::option::of("[a-zA-Z0-9 _-]{0,24}"),
            prop::option::of("[a-zA-Z0-9 _-]{1,20}"),
            any::<bool>(),
        )
            .prop_map(|(current, spoken, next, title, playing)| LyricsLines {
                current,
                spoken,
                next,
                title,
                playing,
            })
    }

    #[derive(Debug, Clone)]
    enum LinesOp {
        Set(LyricsLines),
        Forget,
    }

    /// Commit 48ed3557: Structural regression guards for OS event-loop invariants
    /// that cannot be directly exercised in Tauri's headless mock runtime
    /// (Windows WebView2 deadlock on synchronous command/event-loop creation, and
    /// macOS Dock Reopen when only the lyrics window is visible).
    #[test]
    fn os_event_loop_deadlock_and_macos_reopen_invariants() {
        let lyrics_src = include_str!("lyrics.rs");
        assert!(
            lyrics_src.contains("pub async fn lyrics_toggle("),
            "lyrics_toggle must stay async to prevent Windows WebView2 deadlock (commit 48ed3557)"
        );

        let tray_src = include_str!("tray.rs");
        let lyrics_arm = tray_src
            .split("\"lyrics\" =>")
            .nth(1)
            .and_then(|rest| rest.split("\"unlock-lyrics\"").next())
            .expect("tray must handle the lyrics menu item");
        assert!(
            lyrics_arm.contains("tauri::async_runtime::spawn"),
            "tray lyrics handler must spawn off the event loop (commit 48ed3557)"
        );

        let lib_src = include_str!("lib.rs");
        assert!(
            lib_src.contains("tauri::RunEvent::Reopen { .. }"),
            "macOS Reopen must not gate on has_visible_windows: false (commit 48ed3557)"
        );
        assert!(
            !lib_src.contains("has_visible_windows: false"),
            "macOS Reopen must show main window even while lyrics window is visible (commit 48ed3557)"
        );
    }

    proptest! {
        #![proptest_config(prop_config(32))]

        /// Commit 48ed3557: Arbitrary sequences of `lyrics_lines` updates and `forget`
        /// transitions always keep `lyrics_now` synchronized with the latest playing
        /// state and strictly clear it to `None` whenever the playing page is forgotten.
        #[test]
        fn lyrics_lines_and_forget_track_exact_state_across_arbitrary_sequences(
            ops in prop::collection::vec(
                prop_oneof![
                    lines_strategy().prop_map(LinesOp::Set),
                    Just(LinesOp::Forget),
                ],
                1..=16,
            ),
        ) {
            let app = mock_builder()
                .manage(Lyrics::default())
                .build(mock_context(noop_assets()))
                .unwrap();
            prop_assert_eq!(lyrics_now(app.handle().clone()), None);
            for op in ops {
                let expected = match op {
                    LinesOp::Set(lines) => {
                        lyrics_lines(app.handle().clone(), lines.clone());
                        Some(lines)
                    }
                    LinesOp::Forget => {
                        forget(app.handle());
                        None
                    }
                };
                prop_assert_eq!(lyrics_now(app.handle().clone()), expected);
            }
        }
    }

    proptest! {
        #![proptest_config(prop_config(12))]

        /// Commit 0a857ed8: `toggle()` serializes lookup + window action under
        /// `Lyrics::toggling` so concurrent async toggles cannot race and spawn
        /// duplicate orphan lyrics windows.
        #[test]
        fn concurrent_toggles_block_on_toggling_mutex_before_touching_windows(
            waiters in 1usize..=4usize,
        ) {
            let app = mock_builder()
                .manage(Lyrics::default())
                .build(mock_context(noop_assets()))
                .unwrap();
            // Pre-create a mock lyrics window so the first toggle destroys it without
            // hitting Tauri mock runtime's missing-monitor panic in `primary_monitor()`.
            WebviewWindowBuilder::new(app.handle(), LABEL, WebviewUrl::App(PAGE.into()))
                .build()
                .unwrap();

            let completed = Arc::new(AtomicUsize::new(0));
            let entered = Arc::new(Barrier::new(waiters + 1));
            let mut handles = Vec::with_capacity(waiters);

            {
                let lyrics = app.state::<Lyrics>();
                let _guard = lyrics.toggling.lock().unwrap();
                for _ in 0..waiters {
                    let handle = app.handle().clone();
                    let completed = Arc::clone(&completed);
                    let entered = Arc::clone(&entered);
                    handles.push(std::thread::spawn(move || {
                        entered.wait();
                        // Subsequent waiters may enter `open()` once the first destroys the
                        // mock window; Tauri's mock runtime panics in `primary_monitor()`.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let _ = toggle(&handle);
                        }));
                        completed.fetch_add(1, Ordering::SeqCst);
                    }));
                }
                entered.wait();
                // While `toggling` is held, NO concurrent toggle may complete.
                std::thread::sleep(Duration::from_millis(25));
                prop_assert_eq!(
                    completed.load(Ordering::SeqCst),
                    0,
                    "concurrent toggle bypassed Lyrics::toggling mutex"
                );
            }

            for h in handles {
                h.join().unwrap();
            }
            prop_assert_eq!(completed.load(Ordering::SeqCst), waiters);
        }
    }
}
