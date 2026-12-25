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

#[derive(Debug, Default)]
struct LinesState {
    /// Label of the sole playing main window allowed to publish lyrics lines.
    /// `None` while the picker is showing or before a playing window opens.
    active_window: Option<String>,
    lines: Option<LyricsLines>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum WindowPhase {
    /// No lyrics window exists and none is scheduled to open or reopen.
    #[default]
    Closed,
    /// `open(app, generation)` is running without holding `toggling`.
    /// Subsequent toggles flip `desired_open`; when `open` finishes,
    /// `finish_open_ok` either commits `Open` or transitions to `Destroying`
    /// so the caller destroys the window outside the lock.
    Opening { generation: u64, desired_open: bool },
    /// A lyrics window with this generation is open and live.
    Open { generation: u64 },
    /// `destroy()` is being dispatched or has been queued for `generation`,
    /// awaiting `WindowEvent::Destroyed`. `desired_open` tracks subsequent
    /// toggles so parity converges once destruction completes. `dispatching`
    /// is true until `window.destroy()` returns, enabling rollback on error
    /// while still letting synchronous/concurrent `on_destroyed` advance the
    /// state machine immediately without deadlocking.
    Destroying {
        generation: u64,
        desired_open: bool,
        dispatching: bool,
    },
    /// `WindowEvent::Destroyed` completed with `desired_open == true` and an
    /// off-event-loop task for `ticket` is scheduled to open the replacement.
    Reopening { ticket: u64, desired_open: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToggleStep {
    Open { generation: u64 },
    Destroy { generation: u64 },
    Deferred,
}

#[derive(Debug, Default)]
struct ToggleState {
    next_id: u64,
    phase: WindowPhase,
}

impl ToggleState {
    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Transitions state immediately to a transient phase (`Opening` or
    /// `Destroying`) before the caller releases `toggling` to invoke Tauri's
    /// window APIs, preventing AB-BA deadlocks with `on_destroyed` on the OS
    /// main thread.
    fn plan_toggle(&mut self, window_present: bool) -> ToggleStep {
        match self.phase {
            WindowPhase::Closed => {
                let generation = self.alloc_id();
                if window_present {
                    self.phase = WindowPhase::Destroying {
                        generation,
                        desired_open: false,
                        dispatching: true,
                    };
                    ToggleStep::Destroy { generation }
                } else {
                    self.phase = WindowPhase::Opening {
                        generation,
                        desired_open: true,
                    };
                    ToggleStep::Open { generation }
                }
            }
            WindowPhase::Opening {
                generation,
                desired_open,
            } => {
                self.phase = WindowPhase::Opening {
                    generation,
                    desired_open: !desired_open,
                };
                ToggleStep::Deferred
            }
            WindowPhase::Open { generation } => {
                if window_present {
                    self.phase = WindowPhase::Destroying {
                        generation,
                        desired_open: false,
                        dispatching: true,
                    };
                    ToggleStep::Destroy { generation }
                } else {
                    // The window was already removed from Tauri's registry
                    // (e.g. closed externally just before `on_destroyed` ran).
                    let generation = self.alloc_id();
                    self.phase = WindowPhase::Opening {
                        generation,
                        desired_open: true,
                    };
                    ToggleStep::Open { generation }
                }
            }
            WindowPhase::Destroying {
                generation,
                desired_open,
                dispatching,
            } => {
                self.phase = WindowPhase::Destroying {
                    generation,
                    desired_open: !desired_open,
                    dispatching,
                };
                ToggleStep::Deferred
            }
            WindowPhase::Reopening {
                ticket,
                desired_open,
            } => {
                self.phase = WindowPhase::Reopening {
                    ticket,
                    desired_open: !desired_open,
                };
                ToggleStep::Deferred
            }
        }
    }

    /// Reconciles after `open(app, generation)` succeeds outside the lock.
    /// Returns `true` when `desired_open` flipped `false` during `Opening`
    /// and the caller must destroy the newly built window outside the lock.
    fn finish_open_ok(&mut self, generation: u64) -> bool {
        match self.phase {
            WindowPhase::Opening {
                generation: current,
                desired_open,
            } if current == generation => {
                if desired_open {
                    self.phase = WindowPhase::Open { generation };
                    false
                } else {
                    self.phase = WindowPhase::Destroying {
                        generation,
                        desired_open: false,
                        dispatching: true,
                    };
                    true
                }
            }
            // `on_destroyed(generation)` already observed the window closing
            // before `finish_open_ok` re-acquired the lock.
            _ => false,
        }
    }

    fn finish_open_err(&mut self, generation: u64) {
        if matches!(
            self.phase,
            WindowPhase::Opening {
                generation: current,
                ..
            } if current == generation
        ) {
            self.phase = WindowPhase::Closed;
        }
    }

    fn finish_destroy_ok(&mut self, generation: u64) {
        if let WindowPhase::Destroying {
            generation: current,
            desired_open,
            dispatching: true,
        } = self.phase
            && current == generation
        {
            self.phase = WindowPhase::Destroying {
                generation,
                desired_open,
                dispatching: false,
            };
        }
    }

    fn finish_destroy_err(&mut self, generation: u64) {
        // Roll back only if `on_destroyed(generation)` has not already moved
        // the state machine past this destroy attempt.
        if matches!(
            self.phase,
            WindowPhase::Destroying {
                generation: current,
                dispatching: true,
                ..
            } if current == generation
        ) {
            self.phase = WindowPhase::Open { generation };
        }
    }

    /// Transitions state for a mode-switch close. Returns `Some(generation)`
    /// when the caller must invoke `window.destroy()` outside the lock.
    fn plan_close_for_switch(&mut self, window_present: bool) -> Option<u64> {
        match self.phase {
            WindowPhase::Open { generation } => {
                if window_present {
                    self.phase = WindowPhase::Destroying {
                        generation,
                        desired_open: false,
                        dispatching: true,
                    };
                    Some(generation)
                } else {
                    self.phase = WindowPhase::Closed;
                    None
                }
            }
            WindowPhase::Opening { generation, .. } => {
                self.phase = WindowPhase::Opening {
                    generation,
                    desired_open: false,
                };
                None
            }
            WindowPhase::Destroying {
                generation,
                dispatching,
                ..
            } => {
                self.phase = WindowPhase::Destroying {
                    generation,
                    desired_open: false,
                    dispatching,
                };
                None
            }
            WindowPhase::Reopening { ticket, .. } => {
                self.phase = WindowPhase::Reopening {
                    ticket,
                    desired_open: false,
                };
                None
            }
            WindowPhase::Closed => {
                if window_present {
                    let generation = self.alloc_id();
                    self.phase = WindowPhase::Destroying {
                        generation,
                        desired_open: false,
                        dispatching: true,
                    };
                    Some(generation)
                } else {
                    None
                }
            }
        }
    }

    fn on_destroyed(&mut self, generation: u64) -> Option<u64> {
        match self.phase {
            WindowPhase::Destroying {
                generation: current,
                desired_open,
                ..
            } if current == generation => {
                if desired_open {
                    let ticket = self.alloc_id();
                    self.phase = WindowPhase::Reopening {
                        ticket,
                        desired_open: true,
                    };
                    Some(ticket)
                } else {
                    self.phase = WindowPhase::Closed;
                    None
                }
            }
            WindowPhase::Open {
                generation: current,
            }
            | WindowPhase::Opening {
                generation: current,
                ..
            } if current == generation => {
                self.phase = WindowPhase::Closed;
                None
            }
            _ => None,
        }
    }

    /// Transitions a scheduled reopen `ticket` into `Opening { generation }`
    /// (returning `Some(generation)`) or `Closed` if cancelled first.
    fn plan_reopen(&mut self, ticket: u64) -> Option<u64> {
        match self.phase {
            WindowPhase::Reopening {
                ticket: current,
                desired_open,
            } if current == ticket => {
                if desired_open {
                    let generation = self.alloc_id();
                    self.phase = WindowPhase::Opening {
                        generation,
                        desired_open: true,
                    };
                    Some(generation)
                } else {
                    self.phase = WindowPhase::Closed;
                    None
                }
            }
            _ => None,
        }
    }
}

/// The latest lines, so a window opened between two changes starts with
/// them. A new window always starts unlocked.
#[derive(Default)]
pub struct Lyrics {
    /// Held across storing `lines` and emitting `lyrics-lines`, and across
    /// `activate`/`forget`, so emitted events strictly match store order and
    /// stale outgoing windows cannot write or emit after a mode switch.
    /// Lock order: always `emitting` before `lines`; never combined with `toggling`.
    emitting: Mutex<()>,
    lines: Mutex<LinesState>,
    /// Serializes transitions of `ToggleState`. Never held across Tauri window
    /// creation (`open`) or destruction (`window.destroy`) so `on_destroyed`
    /// on the OS event loop can always acquire it without AB-BA deadlock.
    toggling: Mutex<ToggleState>,
}

fn open<R: Runtime>(
    app: &AppHandle<R>,
    generation: u64,
) -> Result<tauri::WebviewWindow<R>, String> {
    let mut builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App(PAGE.into()))
        .title("kikoeru-neo 桌面歌词")
        .inner_size(WIDTH, HEIGHT)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .maximizable(false)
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
    let window = builder
        .build()
        .map_err(|e| format!("无法打开桌面歌词：{e}"))?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            on_destroyed(&handle, generation);
        }
    });
    Ok(window)
}

fn run_open<R: Runtime>(app: &AppHandle<R>, generation: u64) -> Result<(), String> {
    match open(app, generation) {
        Ok(window) => {
            let needs_destroy = {
                let lyrics = app.state::<Lyrics>();
                let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
                state.finish_open_ok(generation)
            };
            if needs_destroy {
                run_destroy(app, window, generation)?;
            }
            Ok(())
        }
        Err(e) => {
            let lyrics = app.state::<Lyrics>();
            let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
            state.finish_open_err(generation);
            Err(e)
        }
    }
}

fn run_destroy<R: Runtime>(
    app: &AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    generation: u64,
) -> Result<(), String> {
    let result = window
        .destroy()
        .map_err(|e| format!("无法关闭桌面歌词：{e}"));
    let lyrics = app.state::<Lyrics>();
    let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
    match result {
        Ok(()) => {
            state.finish_destroy_ok(generation);
            Ok(())
        }
        Err(e) => {
            state.finish_destroy_err(generation);
            Err(e)
        }
    }
}

fn on_destroyed<R: Runtime>(app: &AppHandle<R>, generation: u64) {
    let reopen_ticket = {
        let lyrics = app.state::<Lyrics>();
        let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
        state.on_destroyed(generation)
    };
    if let Some(ticket) = reopen_ticket {
        // Off the event loop: creating a webview inside a window event
        // handler deadlocks WebView2 on Windows (book/src/desktop.md).
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = finish_reopen(&app, ticket) {
                tracing::warn!(error = %e, "cannot reopen the lyrics window");
            }
        });
    }
}

fn finish_reopen<R: Runtime>(app: &AppHandle<R>, ticket: u64) -> Result<(), String> {
    let generation = {
        let lyrics = app.state::<Lyrics>();
        let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
        state.plan_reopen(ticket)
    };
    let Some(generation) = generation else {
        return Ok(());
    };
    run_open(app, generation)
}

/// Authorizes `window_label` as the sole playing window whose `lyrics_lines`
/// IPCs are accepted, dropping any lines left from the previous page.
pub fn activate<R: Runtime>(app: &AppHandle<R>, window_label: &str) {
    let lyrics = app.state::<Lyrics>();
    let _emitting = lyrics.emitting.lock().expect("lyrics emit mutex poisoned");
    let mut state = lyrics.lines.lock().expect("lyrics mutex poisoned");
    state.active_window = Some(window_label.to_owned());
    state.lines = None;
}

/// Drops the latest lines and revokes the previous playing window when the
/// page that sent them goes away, so a window opened from the picker does not
/// show a track nobody plays and late IPCs from a dying webview are rejected.
pub fn forget<R: Runtime>(app: &AppHandle<R>) {
    let lyrics = app.state::<Lyrics>();
    let _emitting = lyrics.emitting.lock().expect("lyrics emit mutex poisoned");
    let mut state = lyrics.lines.lock().expect("lyrics mutex poisoned");
    state.active_window = None;
    state.lines = None;
}

/// Closes the lyrics window during a mode switch and cancels any pending
/// reopen so the lyrics lifecycle stays synchronized with `toggle()`.
pub fn close<R: Runtime>(app: &AppHandle<R>) {
    let destroy = {
        let lyrics = app.state::<Lyrics>();
        let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
        let window = app.get_webview_window(LABEL);
        state.plan_close_for_switch(window.is_some()).zip(window)
    };
    if let Some((generation, window)) = destroy {
        let _ = run_destroy(app, window, generation);
    }
}

enum ToggleAction<R: Runtime> {
    Open {
        generation: u64,
    },
    Destroy {
        generation: u64,
        window: tauri::WebviewWindow<R>,
    },
    Deferred,
}

/// Opens the window, or closes it when it is open.
pub fn toggle<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let action = {
        let lyrics = app.state::<Lyrics>();
        let mut state = lyrics.toggling.lock().expect("lyrics mutex poisoned");
        let window = app.get_webview_window(LABEL);
        match state.plan_toggle(window.is_some()) {
            ToggleStep::Open { generation } => ToggleAction::Open { generation },
            ToggleStep::Destroy { generation } => ToggleAction::Destroy {
                generation,
                window: window.expect("destroy planned only when window is present"),
            },
            ToggleStep::Deferred => ToggleAction::Deferred,
        }
    };
    match action {
        ToggleAction::Open { generation } => run_open(app, generation),
        ToggleAction::Destroy { generation, window } => run_destroy(app, window, generation),
        ToggleAction::Deferred => Ok(()),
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

/// Stores and emits `lines` only if `caller` is the active playing window.
/// Holding `emitting` across both store and `emit_to` ensures events arrive in
/// exact store order and displayed lyrics converge to the latest stored lines.
pub(crate) fn publish_lines<R: Runtime>(
    app: &AppHandle<R>,
    caller: &str,
    lines: LyricsLines,
) -> bool {
    let lyrics = app.state::<Lyrics>();
    let _emitting = lyrics.emitting.lock().expect("lyrics emit mutex poisoned");
    let accepted = {
        let mut state = lyrics.lines.lock().expect("lyrics mutex poisoned");
        if state.active_window.as_deref() != Some(caller) {
            false
        } else {
            state.lines = Some(lines.clone());
            true
        }
    };
    if accepted {
        let _ = app.emit_to(LABEL, "lyrics-lines", lines);
    }
    accepted
}

#[tauri::command]
pub fn lyrics_lines<R: Runtime>(
    app: AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    lines: LyricsLines,
) {
    publish_lines(&app, window.label(), lines);
}

/// What the window shows when it opens.
#[tauri::command]
pub fn lyrics_now<R: Runtime>(app: AppHandle<R>) -> Option<LyricsLines> {
    app.state::<Lyrics>()
        .lines
        .lock()
        .expect("lyrics mutex poisoned")
        .lines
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
    use tauri::{
        Listener,
        test::{mock_builder, mock_context, noop_assets},
    };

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
        Set { window: usize, lines: LyricsLines },
        Activate(usize),
        Forget,
    }

    #[derive(Debug, Clone, Copy)]
    enum ToggleEvent {
        Toggle,
        FinishOpen,
        FinishDestroyDispatch,
        EventLoopDestroyed,
        RunReopenTask,
        ExternalClose,
        ModeSwitchClose,
        StaleDestroyed(u64),
        StaleReopen(u64),
    }

    fn toggle_event_strategy() -> impl Strategy<Value = ToggleEvent> {
        prop_oneof![
            5 => Just(ToggleEvent::Toggle),
            3 => Just(ToggleEvent::FinishOpen),
            3 => Just(ToggleEvent::FinishDestroyDispatch),
            3 => Just(ToggleEvent::EventLoopDestroyed),
            3 => Just(ToggleEvent::RunReopenTask),
            1 => Just(ToggleEvent::ExternalClose),
            1 => Just(ToggleEvent::ModeSwitchClose),
            1 => (0u64..16).prop_map(ToggleEvent::StaleDestroyed),
            1 => (0u64..16).prop_map(ToggleEvent::StaleReopen),
        ]
    }

    /// Commit 48ed3557 + INV-A1 + A-S3: Structural regression guards for OS
    /// event-loop invariants that cannot be directly exercised in Tauri's
    /// headless mock runtime (Windows WebView2 deadlock on synchronous
    /// command/event-loop creation, macOS Dock Reopen when only the lyrics
    /// window is visible, and non-maximizable lyrics overlay).
    #[test]
    fn os_event_loop_deadlock_and_macos_reopen_invariants() {
        let lyrics_src = include_str!("lyrics.rs");
        assert!(
            lyrics_src.contains("pub async fn lyrics_toggle("),
            "lyrics_toggle must stay async to prevent Windows WebView2 deadlock (commit 48ed3557)"
        );
        let on_destroyed_body = lyrics_src
            .split("fn on_destroyed<R: Runtime>")
            .nth(1)
            .and_then(|rest| rest.split("fn finish_reopen<R: Runtime>").next())
            .expect("lyrics.rs must define on_destroyed");
        assert!(
            on_destroyed_body.contains("tauri::async_runtime::spawn"),
            "on_destroyed must spawn reopen off the event loop to avoid Windows WebView2 deadlock"
        );
        assert!(
            lyrics_src.contains(".maximizable(false)"),
            "lyrics overlay window must not be maximizable (A-S3)"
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

    /// INV-A1 (DesktopLyrics.tla `DesktopLyrics_ToggleParity.cfg` 5-state trace):
    /// Toggle #1 opens, Toggle #2 queues async destroy, Toggle #3 arrives before
    /// `WindowEvent::Destroyed` finishes. Parity must converge to OPEN (3 = odd),
    /// and a 4th toggle before `finish_reopen` runs must cancel reopen back to CLOSED.
    #[test]
    fn inv_a1_triple_toggle_during_async_destroy_converges_to_open() {
        let mut state = ToggleState::default();

        // Toggle #1: Closed -> Opening(1, true) -> Open(1)
        let ToggleStep::Open { generation: g1 } = state.plan_toggle(false) else {
            panic!("first toggle must plan open");
        };
        assert_eq!(
            state.phase,
            WindowPhase::Opening {
                generation: g1,
                desired_open: true,
            }
        );
        assert!(!state.finish_open_ok(g1));
        assert_eq!(state.phase, WindowPhase::Open { generation: g1 });

        // Toggle #2: Open(1) -> Destroying(1, desired_open = false)
        let ToggleStep::Destroy { generation } = state.plan_toggle(true) else {
            panic!("second toggle must plan destroy");
        };
        assert_eq!(generation, g1);
        state.finish_destroy_ok(g1);

        // Toggle #3 while window is STILL present in webview_windows():
        // must NOT send a duplicate destroy; instead records desired_open = true.
        assert_eq!(state.plan_toggle(true), ToggleStep::Deferred);
        assert_eq!(
            state.phase,
            WindowPhase::Destroying {
                generation: g1,
                desired_open: true,
                dispatching: false,
            }
        );

        // Event loop finishes destroying g1 -> schedules off-loop reopen ticket.
        let ticket = state
            .on_destroyed(g1)
            .expect("destruction with desired_open=true must schedule reopen");
        assert_eq!(
            state.phase,
            WindowPhase::Reopening {
                ticket,
                desired_open: true,
            }
        );

        // Spawned reopen task opens g2 -> 3 toggles converge to OPEN.
        let g2 = state
            .plan_reopen(ticket)
            .expect("reopen ticket must produce a fresh generation");
        assert_ne!(g2, g1);
        assert!(!state.finish_open_ok(g2));
        assert_eq!(state.phase, WindowPhase::Open { generation: g2 });

        // Verify a 4th toggle arriving while Reopening cancels it to CLOSED.
        let ToggleStep::Destroy { generation } = state.plan_toggle(true) else {
            panic!("destroy g2");
        };
        assert_eq!(generation, g2);
        state.finish_destroy_ok(g2);
        assert_eq!(state.plan_toggle(true), ToggleStep::Deferred); // desired_open = true
        let ticket2 = state.on_destroyed(g2).unwrap();
        assert_eq!(state.plan_toggle(false), ToggleStep::Deferred); // desired_open = false
        assert_eq!(state.plan_reopen(ticket2), None);
        assert_eq!(state.phase, WindowPhase::Closed);

        // Mode switch cancels pending desired_open while destroying.
        let ToggleStep::Open { generation: g3 } = state.plan_toggle(false) else {
            panic!("open g3");
        };
        assert!(!state.finish_open_ok(g3));
        assert_eq!(state.plan_close_for_switch(true), Some(g3));
        state.finish_destroy_ok(g3);
        assert_eq!(state.plan_toggle(true), ToggleStep::Deferred); // wants open
        assert_eq!(state.plan_close_for_switch(true), None); // switch clears desired_open
        assert_eq!(state.on_destroyed(g3), None);
        assert_eq!(state.phase, WindowPhase::Closed);
    }

    /// INV-A1 deadlock & rollback regression: verifies transient `Opening` and
    /// `Destroying { dispatching: true }` phases never hold `Lyrics.toggling`
    /// across window operations, handle concurrent/synchronous `on_destroyed`,
    /// destroy-on-finish when toggled off during `Opening`, and roll back cleanly
    /// on `open()` / `destroy()` errors (including `Closed + window_present`).
    #[test]
    fn inv_a1_opening_and_destroying_handle_reentrant_events_and_rollbacks() {
        // 1. Opening -> toggle flips desired_open=false -> finish_open_ok demands
        //    destroy outside lock -> synchronous on_destroyed arrives BEFORE
        //    finish_destroy_ok -> converges to Closed cleanly.
        let mut state = ToggleState::default();
        let ToggleStep::Open { generation: g1 } = state.plan_toggle(false) else {
            panic!("plan open g1");
        };
        assert_eq!(state.plan_toggle(false), ToggleStep::Deferred);
        assert_eq!(
            state.phase,
            WindowPhase::Opening {
                generation: g1,
                desired_open: false,
            }
        );
        assert!(state.finish_open_ok(g1), "must destroy newly built window");
        assert_eq!(
            state.phase,
            WindowPhase::Destroying {
                generation: g1,
                desired_open: false,
                dispatching: true,
            }
        );
        // Synchronous WindowEvent::Destroyed during window.destroy() advances
        // state before finish_destroy_ok() runs.
        assert_eq!(state.on_destroyed(g1), None);
        assert_eq!(state.phase, WindowPhase::Closed);
        state.finish_destroy_ok(g1);
        assert_eq!(state.phase, WindowPhase::Closed);

        // 2. Opening -> synchronous on_destroyed arrives BEFORE finish_open_ok
        //    -> state moves to Closed and late finish_open_ok does not corrupt it.
        let ToggleStep::Open { generation: g2 } = state.plan_toggle(false) else {
            panic!("plan open g2");
        };
        assert_eq!(state.on_destroyed(g2), None);
        assert_eq!(state.phase, WindowPhase::Closed);
        assert!(!state.finish_open_ok(g2));
        assert_eq!(state.phase, WindowPhase::Closed);

        // 3. Opening -> open() fails -> rolls back to Closed.
        let ToggleStep::Open { generation: g3 } = state.plan_toggle(false) else {
            panic!("plan open g3");
        };
        state.finish_open_err(g3);
        assert_eq!(state.phase, WindowPhase::Closed);

        // 4. Open -> destroy() fails before on_destroyed -> rolls back to Open;
        //    if on_destroyed already ran before destroy() returned Err, keeps Closed.
        let ToggleStep::Open { generation: g4 } = state.plan_toggle(false) else {
            panic!("plan open g4");
        };
        assert!(!state.finish_open_ok(g4));
        let ToggleStep::Destroy { generation } = state.plan_toggle(true) else {
            panic!("plan destroy g4");
        };
        assert_eq!(generation, g4);
        state.finish_destroy_err(g4);
        assert_eq!(state.phase, WindowPhase::Open { generation: g4 });

        let ToggleStep::Destroy { .. } = state.plan_toggle(true) else {
            panic!("plan destroy g4 retry");
        };
        assert_eq!(state.on_destroyed(g4), None);
        assert_eq!(state.phase, WindowPhase::Closed);
        state.finish_destroy_err(g4);
        assert_eq!(state.phase, WindowPhase::Closed);

        // 5. Closed + window_present == true in plan_close_for_switch enters
        //    Destroying consistently and rolls back on finish_destroy_err.
        let g5 = state
            .plan_close_for_switch(true)
            .expect("untracked window must be destroyed");
        assert_eq!(
            state.phase,
            WindowPhase::Destroying {
                generation: g5,
                desired_open: false,
                dispatching: true,
            }
        );
        state.finish_destroy_err(g5);
        assert_eq!(state.phase, WindowPhase::Open { generation: g5 });
        let g5_retry = state.plan_close_for_switch(true).unwrap();
        assert_eq!(g5_retry, g5);
        state.finish_destroy_ok(g5);
        assert_eq!(state.on_destroyed(g5), None);
        assert_eq!(state.phase, WindowPhase::Closed);

        // 6. Real mock App concurrency test: toggle() and close() release
        //    toggling before calling window.destroy(), so concurrent on_destroyed()
        //    never deadlocks with toggle() / close().
        let app = mock_builder()
            .manage(Lyrics::default())
            .build(mock_context(noop_assets()))
            .unwrap();
        WebviewWindowBuilder::new(app.handle(), LABEL, WebviewUrl::App(PAGE.into()))
            .build()
            .unwrap();
        toggle(app.handle()).unwrap();
        // Window is now in Destroying { generation: 1, desired_open: false, dispatching: false }.
        on_destroyed(app.handle(), 1);
        assert_eq!(
            app.state::<Lyrics>().toggling.lock().unwrap().phase,
            WindowPhase::Closed
        );
        // close() with pre-existing mock window transitions through Destroying cleanly.
        close(app.handle());
        assert_eq!(
            app.state::<Lyrics>().toggling.lock().unwrap().phase,
            WindowPhase::Destroying {
                generation: 2,
                desired_open: false,
                dispatching: false,
            }
        );
        on_destroyed(app.handle(), 2);
        assert_eq!(
            app.state::<Lyrics>().toggling.lock().unwrap().phase,
            WindowPhase::Closed
        );
    }

    /// INV-A2 (DesktopLyrics.tla `DesktopLyrics_StaleLines.cfg` 4-state trace):
    /// Late `lyrics_lines` from a dying outgoing player window after `forget()`
    /// or after switching to a newer playing window cannot repopulate `Lyrics.lines`
    /// or emit events to the lyrics window.
    #[test]
    fn inv_a2_stale_window_cannot_repopulate_after_forget_or_activate() {
        let app = mock_builder()
            .manage(Lyrics::default())
            .build(mock_context(noop_assets()))
            .unwrap();
        let win0 = WebviewWindowBuilder::new(
            app.handle(),
            "main-0",
            WebviewUrl::External("http://127.0.0.1:4321/".parse().unwrap()),
        )
        .build()
        .unwrap();
        let win1 = WebviewWindowBuilder::new(
            app.handle(),
            "main-1",
            WebviewUrl::External("http://127.0.0.1:4322/".parse().unwrap()),
        )
        .build()
        .unwrap();
        let lyrics_win =
            WebviewWindowBuilder::new(app.handle(), LABEL, WebviewUrl::App(PAGE.into()))
                .build()
                .unwrap();

        let emitted = Arc::new(Mutex::new(Vec::<LyricsLines>::new()));
        let emitted_ref = Arc::clone(&emitted);
        lyrics_win.listen("lyrics-lines", move |event| {
            let parsed: LyricsLines = serde_json::from_str(event.payload()).unwrap();
            emitted_ref.lock().unwrap().push(parsed);
        });

        let line = |text: &str| LyricsLines {
            current: Some(text.to_owned()),
            spoken: true,
            next: None,
            title: Some("Track".to_owned()),
            playing: true,
        };

        // No active window yet: updates are rejected.
        lyrics_lines(app.handle().clone(), win0.clone(), line("before-activate"));
        assert_eq!(lyrics_now(app.handle().clone()), None);
        assert!(emitted.lock().unwrap().is_empty());

        // Active main-0 can publish.
        activate(app.handle(), "main-0");
        lyrics_lines(app.handle().clone(), win0.clone(), line("from-0"));
        assert_eq!(lyrics_now(app.handle().clone()), Some(line("from-0")));
        assert_eq!(emitted.lock().unwrap().as_slice(), &[line("from-0")]);

        // Switch to picker calls forget(): dying main-0 cannot repopulate.
        forget(app.handle());
        assert_eq!(lyrics_now(app.handle().clone()), None);
        lyrics_lines(
            app.handle().clone(),
            win0.clone(),
            line("stale-after-forget"),
        );
        assert_eq!(lyrics_now(app.handle().clone()), None);
        assert_eq!(emitted.lock().unwrap().len(), 1);

        // Activate new playing window main-1: dying main-0 stays rejected, main-1 succeeds.
        activate(app.handle(), "main-1");
        lyrics_lines(app.handle().clone(), win0.clone(), line("stale-from-0"));
        assert_eq!(lyrics_now(app.handle().clone()), None);
        assert_eq!(emitted.lock().unwrap().len(), 1);

        lyrics_lines(app.handle().clone(), win1.clone(), line("from-1"));
        assert_eq!(lyrics_now(app.handle().clone()), Some(line("from-1")));
        assert_eq!(
            emitted.lock().unwrap().as_slice(),
            &[line("from-0"), line("from-1")]
        );
    }

    /// INV-A3 (DesktopLyrics.tla `DesktopLyrics_DisplayOrder.cfg` 6-state trace):
    /// Concurrent `lyrics_lines` updates serialize store + emit so the final
    /// event delivered to the lyrics window ALWAYS matches `lyrics_now()`, and a
    /// listener querying `lyrics_now()` during emit never deadlocks.
    #[test]
    fn inv_a3_concurrent_lyrics_lines_converge_display_to_stored_without_deadlock() {
        let app = mock_builder()
            .manage(Lyrics::default())
            .build(mock_context(noop_assets()))
            .unwrap();
        let player = WebviewWindowBuilder::new(
            app.handle(),
            "main-0",
            WebviewUrl::External("http://127.0.0.1:4321/".parse().unwrap()),
        )
        .build()
        .unwrap();
        let lyrics_win =
            WebviewWindowBuilder::new(app.handle(), LABEL, WebviewUrl::App(PAGE.into()))
                .build()
                .unwrap();
        activate(app.handle(), "main-0");

        let delivered = Arc::new(Mutex::new(Vec::<(LyricsLines, Option<LyricsLines>)>::new()));
        let delivered_ref = Arc::clone(&delivered);
        let listener_app = app.handle().clone();
        lyrics_win.listen("lyrics-lines", move |event| {
            // Yield during emit to widen any store-vs-emit race window.
            std::thread::yield_now();
            let payload: LyricsLines = serde_json::from_str(event.payload()).unwrap();
            // Also proves calling `lyrics_now` during emit does not deadlock.
            let stored = lyrics_now(listener_app.clone());
            delivered_ref.lock().unwrap().push((payload, stored));
        });

        const THREADS: usize = 4;
        const UPDATES_PER_THREAD: usize = 25;
        let start = Arc::new(Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let handle = app.handle().clone();
            let win = player.clone();
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                start.wait();
                for seq in 0..UPDATES_PER_THREAD {
                    let lines = LyricsLines {
                        current: Some(format!("t{tid}-s{seq}")),
                        spoken: seq % 2 == 0,
                        next: Some(format!("next-{seq}")),
                        title: Some("Track".to_owned()),
                        playing: true,
                    };
                    lyrics_lines(handle.clone(), win.clone(), lines);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let events = delivered.lock().unwrap();
        assert_eq!(events.len(), THREADS * UPDATES_PER_THREAD);
        for (emitted, observed_stored) in events.iter() {
            assert_eq!(
                observed_stored.as_ref(),
                Some(emitted),
                "emitted event diverged from stored Lyrics.lines"
            );
        }
        assert_eq!(
            events.last().map(|(emitted, _)| emitted.clone()),
            lyrics_now(app.handle().clone()),
            "final displayed lyrics must match final stored Lyrics.lines"
        );
    }

    proptest! {
        #![proptest_config(prop_config(64))]

        /// INV-A1: Across arbitrary interleaved toggles, in-flight `Opening`,
        /// concurrent/synchronous `WindowEvent::Destroyed` during `window.destroy()`,
        /// off-loop reopen tasks, external closes, mode switches, and stale events,
        /// the lyrics window state machine NEVER double-opens, NEVER destroys a
        /// closed window, and ALWAYS converges to exact odd/even parity once quiescent.
        #[test]
        fn inv_a1_toggle_state_machine_preserves_parity_across_arbitrary_async_interleavings(
            events in prop::collection::vec(toggle_event_strategy(), 1..=64),
        ) {
            let mut state = ToggleState::default();
            let mut window_exists = false;
            let mut live_gen: Option<u64> = None;
            let mut pending_open: Option<u64> = None;
            let mut pending_destroy_dispatch: Option<u64> = None;
            let mut pending_destroy_event: Option<u64> = None;
            let mut pending_reopens: Vec<u64> = Vec::new();
            let mut toggles_since_closed: usize = 0;

            for ev in events {
                match ev {
                    ToggleEvent::Toggle => {
                        toggles_since_closed += 1;
                        match state.plan_toggle(window_exists) {
                            ToggleStep::Open { generation } => {
                                prop_assert!(!window_exists, "duplicate window open");
                                prop_assert_eq!(pending_open, None, "concurrent open");
                                pending_open = Some(generation);
                            }
                            ToggleStep::Destroy { generation } => {
                                prop_assert!(window_exists, "destroy with no window");
                                prop_assert_eq!(
                                    pending_destroy_event,
                                    None,
                                    "duplicate destroy sent"
                                );
                                pending_destroy_dispatch = Some(generation);
                                pending_destroy_event = Some(generation);
                            }
                            ToggleStep::Deferred => {}
                        }
                    }
                    ToggleEvent::FinishOpen => {
                        if let Some(generation) = pending_open.take() {
                            prop_assert!(!window_exists, "open completed while window exists");
                            window_exists = true;
                            live_gen = Some(generation);
                            if state.finish_open_ok(generation) {
                                // desired_open flipped false during Opening -> destroy outside lock.
                                prop_assert_eq!(pending_destroy_event, None);
                                pending_destroy_dispatch = Some(generation);
                                pending_destroy_event = Some(generation);
                            }
                        }
                    }
                    ToggleEvent::FinishDestroyDispatch => {
                        if let Some(generation) = pending_destroy_dispatch.take() {
                            state.finish_destroy_ok(generation);
                        }
                    }
                    ToggleEvent::EventLoopDestroyed => {
                        // Can fire BEFORE FinishDestroyDispatch (synchronous destroy completion!).
                        if let Some(generation) = pending_destroy_event.take() {
                            window_exists = false;
                            if live_gen == Some(generation) {
                                live_gen = None;
                            }
                            if let Some(ticket) = state.on_destroyed(generation) {
                                pending_reopens.push(ticket);
                            }
                        }
                    }
                    ToggleEvent::RunReopenTask => {
                        if !pending_reopens.is_empty() {
                            let ticket = pending_reopens.remove(0);
                            if let Some(generation) = state.plan_reopen(ticket) {
                                prop_assert!(!window_exists, "reopen while window exists");
                                prop_assert_eq!(pending_open, None, "reopen while opening");
                                pending_open = Some(generation);
                            }
                        }
                    }
                    ToggleEvent::ExternalClose => {
                        if let Some(generation) = live_gen
                            && pending_destroy_event != Some(generation)
                        {
                            live_gen = None;
                            window_exists = false;
                            let ticket = state.on_destroyed(generation);
                            prop_assert_eq!(ticket, None);
                            toggles_since_closed = 0;
                        }
                    }
                    ToggleEvent::ModeSwitchClose => {
                        if let Some(generation) = state.plan_close_for_switch(window_exists) {
                            prop_assert!(window_exists);
                            prop_assert_eq!(pending_destroy_event, None);
                            pending_destroy_dispatch = Some(generation);
                            pending_destroy_event = Some(generation);
                        }
                        toggles_since_closed = 0;
                    }
                    ToggleEvent::StaleDestroyed(stale_gen) => {
                        if Some(stale_gen) != live_gen
                            && pending_open != Some(stale_gen)
                            && pending_destroy_event != Some(stale_gen)
                        {
                            prop_assert_eq!(state.on_destroyed(stale_gen), None);
                        }
                    }
                    ToggleEvent::StaleReopen(stale_ticket) => {
                        if !pending_reopens.contains(&stale_ticket) {
                            prop_assert_eq!(state.plan_reopen(stale_ticket), None);
                        }
                    }
                }
            }

            // Drain all pending async open/destroy/reopen tasks to quiescence and
            // assert exact InvToggleParity.
            for _ in 0..16 {
                if let Some(generation) = pending_open.take() {
                    prop_assert!(!window_exists);
                    window_exists = true;
                    live_gen = Some(generation);
                    if state.finish_open_ok(generation) {
                        pending_destroy_dispatch = Some(generation);
                        pending_destroy_event = Some(generation);
                    }
                }
                if let Some(generation) = pending_destroy_dispatch.take() {
                    state.finish_destroy_ok(generation);
                }
                if let Some(generation) = pending_destroy_event.take() {
                    window_exists = false;
                    if live_gen == Some(generation) {
                        live_gen = None;
                    }
                    if let Some(ticket) = state.on_destroyed(generation) {
                        pending_reopens.push(ticket);
                    }
                }
                if !pending_reopens.is_empty() {
                    let ticket = pending_reopens.remove(0);
                    if let Some(generation) = state.plan_reopen(ticket) {
                        prop_assert!(!window_exists);
                        pending_open = Some(generation);
                    }
                }
                if pending_open.is_none()
                    && pending_destroy_dispatch.is_none()
                    && pending_destroy_event.is_none()
                    && pending_reopens.is_empty()
                {
                    break;
                }
            }

            prop_assert_eq!(pending_open, None);
            prop_assert_eq!(pending_destroy_dispatch, None);
            prop_assert_eq!(pending_destroy_event, None);
            prop_assert!(pending_reopens.is_empty());

            let expected_open = (toggles_since_closed % 2) == 1;
            prop_assert_eq!(window_exists, expected_open);
            prop_assert_eq!(matches!(state.phase, WindowPhase::Open { .. }), expected_open);
            prop_assert_eq!(matches!(state.phase, WindowPhase::Closed), !expected_open);
        }
    }

    proptest! {
        #![proptest_config(prop_config(32))]

        /// Commit 48ed3557 + INV-A2 + INV-A3: Arbitrary sequences of `activate`,
        /// `lyrics_lines` (from active or stale windows), and `forget` keep
        /// `lyrics_now` and emitted events synchronized with the sole active window
        /// and strictly reject stale or forgotten windows.
        #[test]
        fn lyrics_lines_and_forget_track_exact_state_across_arbitrary_sequences(
            ops in prop::collection::vec(
                prop_oneof![
                    (0usize..3usize, lines_strategy())
                        .prop_map(|(window, lines)| LinesOp::Set { window, lines }),
                    (0usize..3usize).prop_map(LinesOp::Activate),
                    Just(LinesOp::Forget),
                ],
                1..=24,
            ),
        ) {
            let app = mock_builder()
                .manage(Lyrics::default())
                .build(mock_context(noop_assets()))
                .unwrap();
            let windows: Vec<_> = (0..3)
                .map(|idx| {
                    WebviewWindowBuilder::new(
                        app.handle(),
                        format!("main-{idx}"),
                        WebviewUrl::External(format!("http://127.0.0.1:{}/", 4321 + idx).parse().unwrap()),
                    )
                    .build()
                    .unwrap()
                })
                .collect();
            let lyrics_win =
                WebviewWindowBuilder::new(app.handle(), LABEL, WebviewUrl::App(PAGE.into()))
                    .build()
                    .unwrap();
            let emitted = Arc::new(Mutex::new(Vec::<LyricsLines>::new()));
            let emitted_ref = Arc::clone(&emitted);
            lyrics_win.listen("lyrics-lines", move |event| {
                let parsed: LyricsLines = serde_json::from_str(event.payload()).unwrap();
                emitted_ref.lock().unwrap().push(parsed);
            });

            prop_assert_eq!(lyrics_now(app.handle().clone()), None);
            let mut active: Option<usize> = Some(0);
            activate(app.handle(), "main-0");
            let mut expected: Option<LyricsLines> = None;
            let mut expected_emitted: Vec<LyricsLines> = Vec::new();

            for op in ops {
                match op {
                    LinesOp::Set { window, lines } => {
                        lyrics_lines(app.handle().clone(), windows[window].clone(), lines.clone());
                        if active == Some(window) {
                            expected = Some(lines.clone());
                            expected_emitted.push(lines);
                        }
                    }
                    LinesOp::Activate(window) => {
                        activate(app.handle(), &format!("main-{window}"));
                        active = Some(window);
                        expected = None;
                    }
                    LinesOp::Forget => {
                        forget(app.handle());
                        active = None;
                        expected = None;
                    }
                }
                prop_assert_eq!(lyrics_now(app.handle().clone()), expected.clone());
                let got_emitted = emitted.lock().unwrap().clone();
                prop_assert_eq!(got_emitted.as_slice(), expected_emitted.as_slice());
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
