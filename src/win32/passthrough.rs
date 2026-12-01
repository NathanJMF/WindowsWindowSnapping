//! Focus watcher that temporarily restores volatile in-memory Windows snap
//! SPI flags while an elevated window has focus on a non-elevated (`-Standard`)
//! install, and publishes the focused window's elevation status via atomics so
//! the low-level keyboard hook avoids cross-process token lookups on the hot path.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde_json::json;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW, PostThreadMessageW,
    SystemParametersInfoW, TranslateMessage, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZESTART,
    MSG, PM_NOREMOVE, SPI_SETDOCKMOVING, SPI_SETSNAPSIZING, SPI_SETWINARRANGING,
    SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WM_QUIT,
};

use crate::core::trace::Tracer;
use crate::win32::catch_ffi_unwind;
use crate::win32::elevation::is_elevated;
use crate::win32::window::is_foreground_elevated_inaccessible;

const WM_WWS_EVAL_FOCUS: u32 = WM_APP + 0x31;

/// Thread ID of the active `wws-elevated-snap` loop, or `0` when stopped.
static PASSTHROUGH_TID: AtomicU32 = AtomicU32::new(0);

/// Lock-free foreground elevation cache published by `wws-elevated-snap` so
/// `WH_KEYBOARD_LL` can decide whether to pass through `Win+Arrow` in zero syscalls.
///
/// Packs `(valid, elevated, hwnd_u32)` into a single `AtomicU64` so concurrent
/// readers can never observe a torn `(old_hwnd, new_elevated)` pair. Win32
/// user-mode `HWND` handles are 32-bit sign-extended values on 64-bit Windows.
const CACHE_VALID_BIT: u64 = 1 << 63;
const CACHE_ELEVATED_BIT: u64 = 1 << 62;
const CACHE_HWND_MASK: u64 = 0xFFFF_FFFF;

static CACHED_FG_STATE: AtomicU64 = AtomicU64::new(0);

#[inline]
fn encode_hwnd_u32(hwnd: HWND) -> Option<u32> {
    let raw = hwnd.0 as isize;
    if raw == 0 || (raw as i32) as isize != raw {
        return None;
    }
    Some(raw as i32 as u32)
}

/// Returns the cached elevated-inaccessible verdict for `hwnd` if it matches
/// the most recently observed foreground window on the passthrough watcher.
#[inline]
pub(crate) fn cached_foreground_elevated(hwnd: HWND) -> Option<bool> {
    let hwnd_u32 = encode_hwnd_u32(hwnd)?;
    let packed = CACHED_FG_STATE.load(Ordering::Acquire);
    if (packed & CACHE_VALID_BIT) != 0 && (packed & CACHE_HWND_MASK) == u64::from(hwnd_u32) {
        Some((packed & CACHE_ELEVATED_BIT) != 0)
    } else {
        None
    }
}

fn publish_foreground_cache(hwnd: HWND, elevated: bool) {
    let packed = match encode_hwnd_u32(hwnd) {
        Some(hwnd_u32) => {
            CACHE_VALID_BIT | if elevated { CACHE_ELEVATED_BIT } else { 0 } | u64::from(hwnd_u32)
        }
        None => 0,
    };
    CACHED_FG_STATE.store(packed, Ordering::Release);
}

fn clear_foreground_cache() {
    CACHED_FG_STATE.store(0, Ordering::Release);
}

/// Which native Windows SPI snap flags were originally enabled by the user and
/// can be temporarily restored in-memory while an elevated window has focus on
/// a non-elevated (`-Standard`) `wws` instance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassthroughFlags {
    pub win_arranging: bool,
    pub dock_moving: bool,
    pub snap_sizing: bool,
}

impl PassthroughFlags {
    pub fn any(self) -> bool {
        self.win_arranging || self.dock_moving || self.snap_sizing
    }
}

/// Volatile (in-memory only, zero registry writes, zero broadcasts) SPI setter
/// used to temporarily re-enable Windows native snapping while an elevated
/// window is focused on a non-elevated install.
pub(crate) trait PassthroughSpiBackend {
    fn set_spi_volatile(&self, action: SYSTEM_PARAMETERS_INFO_ACTION, value: bool);
}

struct VolatileWin32SpiBackend;

impl PassthroughSpiBackend for VolatileWin32SpiBackend {
    fn set_spi_volatile(&self, action: SYSTEM_PARAMETERS_INFO_ACTION, value: bool) {
        // SAFETY: `SPI_SETWINARRANGING`, `SPI_SETDOCKMOVING`, and `SPI_SETSNAPSIZING`
        // take their boolean value in `uiParam` with `pvParam = None` and flags = 0
        // (volatile in-memory update only, no registry write or broadcast).
        let _ = unsafe {
            SystemParametersInfoW(
                action,
                u32::from(value),
                None,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
    }
}

/// Pure, unit-testable state machine toggling volatile Windows SPI snap flags
/// when focus enters/leaves an elevated window on a non-elevated `wws` instance.
pub(crate) struct PassthroughController<B: PassthroughSpiBackend> {
    flags: PassthroughFlags,
    active: bool,
    backend: B,
}

impl<B: PassthroughSpiBackend> PassthroughController<B> {
    pub fn new(flags: PassthroughFlags, backend: B) -> Self {
        Self {
            flags,
            active: false,
            backend,
        }
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Transitions passthrough state if needed. Returns `true` if a transition
    /// occurred.
    pub fn set_elevated_focus(&mut self, elevated_focused: bool) -> bool {
        if elevated_focused == self.active || !self.flags.any() {
            return false;
        }
        if elevated_focused {
            // Enable SPI_SETWINARRANGING first so Windows accepts re-enabling
            // SPI_SETDOCKMOVING and SPI_SETSNAPSIZING.
            if self.flags.win_arranging {
                self.backend.set_spi_volatile(SPI_SETWINARRANGING, true);
            }
            if self.flags.dock_moving {
                self.backend.set_spi_volatile(SPI_SETDOCKMOVING, true);
            }
            if self.flags.snap_sizing {
                self.backend.set_spi_volatile(SPI_SETSNAPSIZING, true);
            }
        } else {
            if self.flags.dock_moving {
                self.backend.set_spi_volatile(SPI_SETDOCKMOVING, false);
            }
            if self.flags.snap_sizing {
                self.backend.set_spi_volatile(SPI_SETSNAPSIZING, false);
            }
            if self.flags.win_arranging {
                self.backend.set_spi_volatile(SPI_SETWINARRANGING, false);
            }
        }
        self.active = elevated_focused;
        true
    }
}

unsafe extern "system" fn passthrough_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _time: u32,
) {
    catch_ffi_unwind((), || {
        if event == EVENT_SYSTEM_FOREGROUND || event == EVENT_SYSTEM_MOVESIZESTART {
            let tid = PASSTHROUGH_TID.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: Posting an application message (`WM_WWS_EVAL_FOCUS`) to
                // our own message-loop thread avoids holding any borrow across
                // Win32 calls or doing cross-process token work inside the hook.
                unsafe {
                    let _ = PostThreadMessageW(
                        tid,
                        WM_WWS_EVAL_FOCUS,
                        WPARAM(hwnd.0 as usize),
                        LPARAM(0),
                    );
                }
            }
        }
    });
}

fn evaluate_hwnd(
    hwnd: HWND,
    controller: &mut PassthroughController<VolatileWin32SpiBackend>,
    tracer: &Tracer,
) {
    let elevated_target = !hwnd.0.is_null() && is_foreground_elevated_inaccessible(hwnd);
    publish_foreground_cache(hwnd, elevated_target);
    if controller.set_elevated_focus(elevated_target) {
        tracer.trace_with("elevated-snap-passthrough", || {
            json!({
                "active": elevated_target,
                "hwnd": hwnd.0 as isize,
            })
        });
    }
}

/// RAII focus watcher that temporarily restores regular Windows snapping
/// (volatile in-memory SPI flags only) while an elevated window has focus on a
/// non-elevated (`-Standard`) install, and re-disables it as soon as focus
/// returns to a normal app.
///
/// Must be stopped/dropped BEFORE [`crate::win32::SettingsGuard::restore`].
pub struct ElevatedSnapPassthrough {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl ElevatedSnapPassthrough {
    /// Starts the focus watcher when running non-elevated and at least one
    /// original Windows snap SPI flag was enabled. Returns `None` when running
    /// elevated (since elevated `wws` snaps Admin windows directly) or when no
    /// native snap flags were originally enabled.
    pub fn start(flags: PassthroughFlags, tracer: Arc<Tracer>) -> Option<Self> {
        if is_elevated() || !flags.any() {
            return None;
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let join_handle = thread::Builder::new()
            .name("wws-elevated-snap".to_string())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: `PeekMessageW(..., PM_NOREMOVE)` forces creation of this
                // thread's Win32 message queue before `ready_tx` publishes `tid`.
                unsafe {
                    let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }

                // SAFETY: `GetCurrentThreadId` has no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                PASSTHROUGH_TID.store(tid, Ordering::Release);

                // SAFETY: Out-of-context WinEvent hooks invoke `passthrough_win_event_proc`
                // on this thread's message loop; both handles are unhooked before exit.
                let hook_fg = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_FOREGROUND,
                        None,
                        Some(passthrough_win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };
                // SAFETY: Same as `hook_fg` above.
                let hook_move = unsafe {
                    SetWinEventHook(
                        EVENT_SYSTEM_MOVESIZESTART,
                        EVENT_SYSTEM_MOVESIZESTART,
                        None,
                        Some(passthrough_win_event_proc),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                };

                if hook_fg.is_invalid() || hook_move.is_invalid() {
                    // Clean up whichever hook succeeded so we never run half-installed.
                    // SAFETY: Only valid handles returned by `SetWinEventHook` are unhooked.
                    unsafe {
                        if !hook_fg.is_invalid() {
                            let _ = UnhookWinEvent(hook_fg);
                        }
                        if !hook_move.is_invalid() {
                            let _ = UnhookWinEvent(hook_move);
                        }
                    }
                    PASSTHROUGH_TID.store(0, Ordering::Release);
                    clear_foreground_cache();
                    let _ = ready_tx.send(Err("SetWinEventHook failed".to_string()));
                    return;
                }

                let mut controller = PassthroughController::new(flags, VolatileWin32SpiBackend);

                // Sync initial state against whichever window is currently focused.
                // SAFETY: `GetForegroundWindow` is a read-only Win32 query.
                let initial_fg = unsafe { GetForegroundWindow() };
                evaluate_hwnd(initial_fg, &mut controller, &tracer);

                let _ = ready_tx.send(Ok(tid));

                loop {
                    // SAFETY: Standard Win32 thread message loop with valid stack `MSG`.
                    let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    if msg.hwnd.0.is_null() && msg.message == WM_WWS_EVAL_FOCUS {
                        let target = HWND(msg.wParam.0 as *mut c_void);
                        evaluate_hwnd(target, &mut controller, &tracer);
                        continue;
                    }
                    // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                // SAFETY: Both hook handles are valid and owned by this thread.
                unsafe {
                    let _ = UnhookWinEvent(hook_fg);
                    let _ = UnhookWinEvent(hook_move);
                }
                PASSTHROUGH_TID.store(0, Ordering::Release);
                clear_foreground_cache();

                // Ensure volatile SPI flags return to disabled BEFORE
                // SettingsGuard::restore inspects them.
                controller.set_elevated_focus(false);
            })
            .ok()?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Some(Self {
                thread_id,
                join_handle: Some(join_handle),
            }),
            _ => {
                let _ = join_handle.join();
                None
            }
        }
    }

    pub fn stop(&mut self) {
        if let Some(handle) = self.join_handle.take() {
            // SAFETY: `self.thread_id` was captured after the worker thread created
            // its Win32 message queue; posting `WM_QUIT` terminates its loop cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = handle.join();
        }
    }
}

impl Drop for ElevatedSnapPassthrough {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct RecordingSpiBackend {
        calls: RefCell<Vec<(u32, bool)>>,
    }

    impl RecordingSpiBackend {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl PassthroughSpiBackend for RecordingSpiBackend {
        fn set_spi_volatile(&self, action: SYSTEM_PARAMETERS_INFO_ACTION, value: bool) {
            self.calls.borrow_mut().push((action.0, value));
        }
    }

    #[test]
    fn passthrough_controller_orders_spi_enables_and_disables_and_is_idempotent() {
        let flags = PassthroughFlags {
            win_arranging: true,
            dock_moving: true,
            snap_sizing: true,
        };
        let mut ctrl = PassthroughController::new(flags, RecordingSpiBackend::new());
        assert!(!ctrl.is_active());

        assert!(!ctrl.set_elevated_focus(false));
        assert!(ctrl.backend.calls.borrow().is_empty());

        assert!(ctrl.set_elevated_focus(true));
        assert!(ctrl.is_active());
        assert_eq!(
            *ctrl.backend.calls.borrow(),
            vec![
                (SPI_SETWINARRANGING.0, true),
                (SPI_SETDOCKMOVING.0, true),
                (SPI_SETSNAPSIZING.0, true),
            ]
        );

        ctrl.backend.calls.borrow_mut().clear();
        assert!(!ctrl.set_elevated_focus(true));
        assert!(ctrl.backend.calls.borrow().is_empty());

        assert!(ctrl.set_elevated_focus(false));
        assert!(!ctrl.is_active());
        assert_eq!(
            *ctrl.backend.calls.borrow(),
            vec![
                (SPI_SETDOCKMOVING.0, false),
                (SPI_SETSNAPSIZING.0, false),
                (SPI_SETWINARRANGING.0, false),
            ]
        );
    }

    #[test]
    fn packed_foreground_cache_roundtrips_handles_and_flags_atomically() {
        clear_foreground_cache();
        let h1 = HWND(0x0012_3456 as *mut c_void);
        let h2 = HWND((-0x0001_0000_i32 as isize) as *mut c_void);
        assert_eq!(cached_foreground_elevated(h1), None);

        publish_foreground_cache(h1, true);
        assert_eq!(cached_foreground_elevated(h1), Some(true));
        assert_eq!(cached_foreground_elevated(h2), None);

        publish_foreground_cache(h2, false);
        assert_eq!(cached_foreground_elevated(h2), Some(false));
        assert_eq!(cached_foreground_elevated(h1), None);

        clear_foreground_cache();
        assert_eq!(cached_foreground_elevated(h2), None);
    }
}
