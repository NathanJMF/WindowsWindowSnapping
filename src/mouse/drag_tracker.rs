//! Interactive mouse window drag detection, move-vs-resize classification,
//! edge/corner snap hit-testing, untile-on-drag-out, top-edge grab conversion
//! for top-snapped windows, and optional drag-from-maximize.
//!
//! Uses only documented Win32 APIs:
//! - `SetWinEventHook` (`EVENT_SYSTEM_MOVESIZESTART`, `EVENT_OBJECT_LOCATIONCHANGE`,
//!   `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_OBJECT_DESTROY`)
//! - Dedicated `WH_MOUSE_LL` hook thread (`wws-mouse-hook`) isolated from all
//!   cross-process IPC (`SendMessageTimeoutW`, `SetWindowPos`, `OpenProcess`) so
//!   cursor movement can never stall or trigger Windows' `LowLevelHooksTimeout`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetAncestor, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowPlacement, GetWindowThreadProcessId, KillTimer, PeekMessageW, PostMessageW,
    PostThreadMessageW, SendMessageTimeoutW, SetTimer, SetWindowPlacement, SetWindowsHookExW,
    ShowWindow, TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, CHILDID_SELF,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_MOVESIZEEND,
    EVENT_SYSTEM_MOVESIZESTART, GA_ROOT, HHOOK, HTCAPTION, HTMAXBUTTON, HTTOP, MSG, MSLLHOOKSTRUCT,
    OBJID_WINDOW, PM_NOREMOVE, SC_MOVE, SMTO_ABORTIFHUNG, SMTO_NORMAL, SM_CXDRAG, SM_CYDRAG,
    SM_SWAPBUTTON, SW_RESTORE, SW_SHOWNORMAL, WH_MOUSE_LL, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CANCELMODE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCHITTEST, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCOMMAND, WM_TIMER,
};

use crate::core::geometry::{same_frame, same_size, Rect, Size, DEFAULT_TOLERANCE};
use crate::core::monitor::{scale_px_for_dpi, MonitorRect};
use crate::core::mouse_zones::{
    exceeded_drag_threshold, hit_test_zone, restore_rect_under_cursor, ZoneDwellTracker, ZoneHit,
};
use crate::mouse::drag_state::{
    candidate_caption_probe_offsets, effective_untile_grab_offset, is_in_top_edge_snap_strip,
    pack_lparam, resolve_release_hit, should_sync_maximized_restore_on_click, unpack_lparam,
};
use crate::win32::dpi::{dpi_for_window, enumerate_monitors, monitor_for_window};
use crate::win32::window::{
    compensate_for_insets, frame_insets, is_borderless_fullscreen,
    is_foreground_elevated_inaccessible, is_maximized, is_resizable, is_snappable, is_valid_window,
    normal_rect, raw_rect, screen_to_workspace_rect, set_window_visible_rect,
    set_window_visible_rect_async, sync_maximized_normal_rect, visible_rect, TransitionGuard,
};
use crate::win32::{catch_ffi_unwind, primary_mouse_button_down};

pub use crate::mouse::drag_state::{
    hwnd_from_raw, hwnd_to_raw, DragEvent, DragKind, DragTrackerConfig, MoveResizeClassifier,
    UntiledStore,
};

/// Poll interval (ms) while a drag is active so shared-edge dwell fires even
/// when the cursor is held stationary, and Escape/release safety nets run.
const DRAG_POLL_MS: u32 = 16;
/// Grace period (ms) when the primary mouse button appears released before
/// assuming a missed `EVENT_SYSTEM_MOVESIZEEND`.
const RELEASE_GRACE_MS: u64 = 150;
/// Timeout (ms) for off-hook `SendMessageTimeoutW(WM_NCHITTEST)`.
const NCHITTEST_TIMEOUT_MS: u32 = 50;
/// Window during which a synthetic `MOVESIZEEND`/`MOVESIZESTART` from
/// proportional untile re-anchoring is folded into the ongoing drag.
const REANCHOR_WINDOW_MS: u64 = 250;
/// Window during which a drag-from-maximize restore hands its preserved
/// `untiled_rect` to the immediately following `MOVESIZESTART`.
const MAX_DRAG_HANDOFF_MS: u64 = 600;
/// Window during which a top-edge `HTTOP` click on a top-snapped window
/// converts the immediately following resize loop into a caption drag.
const TOP_EDGE_GRAB_WINDOW_MS: u64 = 350;
/// Guard window preventing repeated conversion of the synthetic
/// `SC_MOVE | HTCAPTION` drag we just initiated (cleared immediately on
/// `MOVESIZESTART`, button-up, or window destroy).
const TOP_EDGE_CONVERTED_GUARD_MS: u64 = 600;

/// Custom thread messages posted from the isolated `WH_MOUSE_LL` thread and
/// `SetWinEventHook` callbacks to the drag-tracker message loop.
const WM_DRAG_MOUSE_DOWN: u32 = WM_APP + 0x51;
const WM_DRAG_MOUSE_MOVE: u32 = WM_APP + 0x52;
const WM_DRAG_MOUSE_UP: u32 = WM_APP + 0x53;
/// Wakes `GetMessageW` when `win_event_proc` enqueues events into `RAW_WIN_EVENTS`.
const WM_WINEVENT_WAKE: u32 = WM_APP + 0x54;

/// Fast-path atomic flag so `WH_MOUSE_LL` returns in ~10 ns on normal mouse moves.
static WATCHING_MAX_DRAG: AtomicBool = AtomicBool::new(false);
/// Set while `pending_top_edge_grab` or `converted_top_edge_until` is armed so
/// `WH_MOUSE_LL` posts `WM_DRAG_MOUSE_UP` to clear stale top-edge state without
/// forwarding `WM_MOUSEMOVE`.
static WATCHING_TOP_EDGE_UP: AtomicBool = AtomicBool::new(false);
/// Thread ID of `wws-mouse-drag` targeted by `win_event_proc` and `low_level_mouse_proc`.
static TRACKER_TARGET_TID: AtomicU32 = AtomicU32::new(0);

/// Owned handle to the background WinEvent tracker (and isolated `WH_MOUSE_LL` thread).
///
/// Dropping `DragTracker` posts `WM_QUIT`, unhooks all Win32 hooks cleanly, and
/// joins its background threads.
pub struct DragTracker {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl DragTracker {
    /// Starts the drag tracker on a dedicated Win32 message-loop thread.
    pub fn start(
        config: DragTrackerConfig,
        untiled_store: Arc<UntiledStore>,
        tx: mpsc::Sender<DragEvent>,
    ) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();

        let join = thread::Builder::new()
            .name("wws-mouse-drag".to_string())
            .spawn(move || {
                run_tracker_thread(config, untiled_store, tx, &ready_tx);
            })
            .map_err(|e| format!("failed to spawn mouse drag tracker thread: {e}"))?;

        let thread_id = match ready_rx.recv() {
            Ok(Ok(tid)) => tid,
            Ok(Err(err)) => {
                let _ = join.join();
                return Err(err);
            }
            Err(_) => {
                let _ = join.join();
                return Err("mouse drag tracker thread exited before initialization".to_string());
            }
        };

        Ok(Self {
            thread_id,
            join: Some(join),
        })
    }

    /// Stops the drag tracker thread and unhooks all Win32 hooks.
    pub fn stop(&mut self) {
        if let Some(join) = self.join.take() {
            // SAFETY: `self.thread_id` was captured after `wws-mouse-drag` created
            // its message queue; posting `WM_QUIT` wakes `GetMessageW` cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = join.join();
        }
    }
}

impl Drop for DragTracker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Dedicated ultra-fast thread hosting `WH_MOUSE_LL` so blocking cross-process
/// IPC on `wws-mouse-drag` can NEVER delay the OS mouse hook or trigger
/// Windows' `LowLevelHooksTimeout` silent unhook.
struct MouseLlHookGuard {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl MouseLlHookGuard {
    fn start() -> Option<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let join = thread::Builder::new()
            .name("wws-mouse-hook".to_string())
            .spawn(move || {
                let mut msg = MSG::default();
                // SAFETY: `PeekMessageW(..., PM_NOREMOVE)` creates the hook thread's message queue.
                unsafe {
                    let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }

                // SAFETY: `GetModuleHandleW(None)` retrieves the current executable HMODULE.
                let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
                // SAFETY: Installs `WH_MOUSE_LL` on this dedicated fast thread; unhooked before exit.
                let hook = match unsafe {
                    SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), hmodule, 0)
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("SetWindowsHookExW(WH_MOUSE_LL): {e}")));
                        return;
                    }
                };

                // SAFETY: `GetCurrentThreadId` has no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                if ready_tx.send(Ok(tid)).is_err() {
                    // SAFETY: Unhooking our owned `HHOOK` on aborted startup.
                    unsafe {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                    return;
                }

                loop {
                    // SAFETY: Standard Win32 thread message loop with valid stack `MSG`.
                    let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                // SAFETY: `hook` is owned by this thread and unhooked exactly once.
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .ok()?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Some(Self {
                thread_id,
                join: Some(join),
            }),
            _ => {
                let _ = join.join();
                None
            }
        }
    }
}

impl Drop for MouseLlHookGuard {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            // SAFETY: Posting `WM_QUIT` terminates `wws-mouse-hook`'s message loop cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = join.join();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RawWinEvent {
    event: u32,
    hwnd: HWND,
}

thread_local! {
    /// Lock-free single-thread queue populated by `win_event_proc` so Win32
    /// callbacks never hold a `RefCell` borrow across re-entrant Win32 calls.
    static RAW_WIN_EVENTS: RefCell<VecDeque<RawWinEvent>> = const { RefCell::new(VecDeque::new()) };
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    catch_ffi_unwind((), || {
        if hwnd.0.is_null() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
            return;
        }
        let was_empty = RAW_WIN_EVENTS.with(|queue| {
            let Ok(mut q) = queue.try_borrow_mut() else {
                return false;
            };
            let empty = q.is_empty();
            q.push_back(RawWinEvent { event, hwnd });
            empty
        });
        if was_empty {
            let tid = TRACKER_TARGET_TID.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: Posts a coalesced wake message to `wws-mouse-drag`.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_WINEVENT_WAKE, WPARAM(0), LPARAM(0));
                }
            }
        }
    });
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Forwarding to `CallNextHookEx` is always safe for `WH_MOUSE_LL`.
    let pass_through = || unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };

    catch_ffi_unwind(LRESULT(0), || {
        if code < 0 || lparam.0 == 0 {
            return pass_through();
        }

        let msg = wparam.0 as u32;
        if msg == WM_MOUSEMOVE {
            // Fast path: 1 relaxed atomic load (~10 ns) on normal cursor motion.
            if WATCHING_MAX_DRAG.load(Ordering::Relaxed) {
                // SAFETY: For `WH_MOUSE_LL` with `code >= 0`, `lparam` points to `MSLLHOOKSTRUCT`.
                let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
                let tid = TRACKER_TARGET_TID.load(Ordering::Acquire);
                if tid != 0 {
                    // SAFETY: Non-blocking post to `wws-mouse-drag`.
                    unsafe {
                        let _ = PostThreadMessageW(
                            tid,
                            WM_DRAG_MOUSE_MOVE,
                            WPARAM(0),
                            pack_lparam(info.pt.x, info.pt.y),
                        );
                    }
                }
            }
            return pass_through();
        }

        // Respect Windows' left-handed swapped-buttons setting (`SM_SWAPBUTTON`).
        // SAFETY: `GetSystemMetrics(SM_SWAPBUTTON)` is a fast read-only local query.
        let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
        let primary_down = if swapped {
            WM_RBUTTONDOWN
        } else {
            WM_LBUTTONDOWN
        };
        let primary_up = if swapped { WM_RBUTTONUP } else { WM_LBUTTONUP };

        if msg == primary_down {
            // SAFETY: For `WH_MOUSE_LL` with `code >= 0`, `lparam` points to `MSLLHOOKSTRUCT`.
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let tid = TRACKER_TARGET_TID.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: Non-blocking post to `wws-mouse-drag`.
                unsafe {
                    let _ = PostThreadMessageW(
                        tid,
                        WM_DRAG_MOUSE_DOWN,
                        WPARAM(0),
                        pack_lparam(info.pt.x, info.pt.y),
                    );
                }
            }
        } else if msg == primary_up
            && (WATCHING_MAX_DRAG.swap(false, Ordering::Relaxed)
                | WATCHING_TOP_EDGE_UP.swap(false, Ordering::Relaxed))
        {
            let tid = TRACKER_TARGET_TID.load(Ordering::Acquire);
            if tid != 0 {
                // SAFETY: Non-blocking post to `wws-mouse-drag`.
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_DRAG_MOUSE_UP, WPARAM(0), LPARAM(0));
                }
            }
        }

        pass_through()
    })
}

#[inline]
fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: `pt` is valid stack storage for `GetCursorPos`.
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

#[inline]
fn is_key_down(vk: u16) -> bool {
    // SAFETY: `GetAsyncKeyState` is a pure read-only Win32 key-state query.
    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

/// Queries `WM_NCHITTEST` with a short timeout (`SMTO_ABORTIFHUNG`) so hung
/// windows can never stall our tracker thread.
fn nchittest_safe(hwnd: HWND, x: i32, y: i32) -> Option<isize> {
    let mut result: usize = 0;
    // SAFETY: `WM_NCHITTEST` with `SMTO_ABORTIFHUNG` and valid stack `result`
    // is a documented read-only hit-test query.
    let res = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            pack_lparam(x, y),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            NCHITTEST_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    if res.0 == 0 {
        None
    } else {
        Some(result as isize)
    }
}

/// Sends `WM_CANCELMODE` with a short timeout to cleanly abort a window's active
/// modal move/size loop. Returns `true` only if the target responded within the timeout.
fn cancel_modal_mode_safe(hwnd: HWND) -> bool {
    let mut ignored: usize = 0;
    // SAFETY: `WM_CANCELMODE` with `SMTO_ABORTIFHUNG` safely requests exit from
    // an active move/size capture loop with a 50 ms timeout.
    let res = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_CANCELMODE,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            NCHITTEST_TIMEOUT_MS,
            Some(&mut ignored),
        )
    };
    res.0 != 0
}

/// After shrinking a snapped/maximized window back to its restored floating rect,
/// verify that `cursor` still lands on `HTCAPTION` (empty draggable titlebar).
///
/// Aborts immediately on the first `None` (timeout/hung window) from
/// `nchittest_safe` so an unresponsive window can never stall the tracker thread.
fn adjust_restored_rect_for_caption(
    hwnd: HWND,
    actual: Rect,
    cursor: (i32, i32),
    dpi: u32,
) -> Rect {
    if actual.width <= 0 || actual.height <= 0 {
        return actual;
    }
    match nchittest_safe(hwnd, cursor.0, cursor.1) {
        None => return actual,
        Some(ht) if ht == HTCAPTION as isize => return actual,
        Some(_) => {}
    }

    let margin = scale_px_for_dpi(16, dpi).min((actual.width / 4).max(1));
    let step = (actual.width / 16).clamp(
        scale_px_for_dpi(24, dpi).max(12),
        scale_px_for_dpi(48, dpi).max(24),
    );
    let start_local_x = cursor.0 - actual.x;
    let probes = candidate_caption_probe_offsets(actual.width, start_local_x, margin, step);

    // 1. First search horizontally at the current cursor row (zero vertical shift).
    let min_y = scale_px_for_dpi(8, dpi).max(2);
    let max_y = (actual.height / 4).max(min_y);
    let row_y = cursor.1.clamp(actual.y + min_y, actual.y + max_y);
    for &lx in &probes {
        let px = actual.x + lx;
        match nchittest_safe(hwnd, px, row_y) {
            None => return actual,
            Some(ht) if ht == HTCAPTION as isize => {
                let shifted = Rect {
                    x: actual.x + (cursor.0 - px),
                    y: actual.y + (cursor.1 - row_y),
                    width: actual.width,
                    height: actual.height,
                };
                return set_window_visible_rect(hwnd, shifted).unwrap_or(shifted);
            }
            Some(_) => {}
        }
    }

    // 2. Fallback when the tab bar is completely full of tabs: probe the thin
    //    caption strip along the top edge of a restored browser window (~6 logical px).
    let top_strip_y = actual.y + scale_px_for_dpi(6, dpi).max(2);
    if (top_strip_y - row_y).abs() >= 2 {
        let cx = actual.x + start_local_x.clamp(margin, (actual.width - 1 - margin).max(margin));
        for px in std::iter::once(cx).chain(probes.iter().map(|&lx| actual.x + lx)) {
            match nchittest_safe(hwnd, px, top_strip_y) {
                None => return actual,
                Some(ht) if ht == HTCAPTION as isize => {
                    let shifted = Rect {
                        x: actual.x + (cursor.0 - px),
                        y: actual.y + (cursor.1 - top_strip_y),
                        width: actual.width,
                        height: actual.height,
                    };
                    return set_window_visible_rect(hwnd, shifted).unwrap_or(shifted);
                }
                Some(_) => {}
            }
        }
    }

    actual
}

/// Start Windows' native mouse caption move loop (`WM_SYSCOMMAND` with
/// `SC_MOVE | HTCAPTION`) directly, bypassing custom `WM_NCLBUTTONDOWN` tab-strip
/// handlers in Chromium/Electron/browsers. Returns `true` if posted successfully.
fn post_native_caption_move(hwnd: HWND, cursor: (i32, i32)) -> bool {
    let sc_move_caption = (SC_MOVE | HTCAPTION) as usize;
    // SAFETY: Posting `WM_SYSCOMMAND(SC_MOVE | HTCAPTION)` is a documented
    // asynchronous Win32 message initiating interactive window move.
    unsafe {
        PostMessageW(
            hwnd,
            WM_SYSCOMMAND,
            WPARAM(sc_move_caption),
            pack_lparam(cursor.0, cursor.1),
        )
        .is_ok()
    }
}

/// Reads the normal (unmaximized) visible screen rectangle from
/// `GetWindowPlacement`, falling back to a centered 70% rectangle if
/// `WINDOWPLACEMENT` had degenerate bounds.
fn fallback_normal_rect(hwnd: HWND, fallback_work_area: Rect) -> Rect {
    if let Some(norm) = normal_rect(hwnd) {
        if norm.width >= 120 && norm.height >= 120 {
            return norm;
        }
    }
    let w = ((fallback_work_area.width as f64) * 0.7).round() as i32;
    let h = ((fallback_work_area.height as f64) * 0.7).round() as i32;
    Rect {
        x: fallback_work_area.x + (fallback_work_area.width - w) / 2,
        y: fallback_work_area.y + (fallback_work_area.height - h) / 2,
        width: w.max(200),
        height: h.max(150),
    }
}

struct ActiveDrag {
    hwnd: HWND,
    initial_visible_rect: Rect,
    start_cursor: (i32, i32),
    grab_offset: (i32, i32),
    classifier: MoveResizeClassifier,
    resize_emitted: bool,
    untile_candidate: Option<Rect>,
    preserved_untiled_rect: Option<Rect>,
    untiled_in_this_drag: bool,
    monitors: Vec<MonitorRect>,
    dwell: ZoneDwellTracker,
    last_emitted_hit: Option<ZoneHit>,
    cancelled: bool,
    used_primary_button: bool,
    button_released_at: Option<Instant>,
    location_hook: HWINEVENTHOOK,
    reanchoring_until: Option<Instant>,
    /// `true` when this drag originated from converting an `HTTOP` top-edge click
    /// on a top-snapped window into `SC_MOVE | HTCAPTION`, so untile-on-drag-out
    /// treats it as a caption drag and clamps the vertical grab offset into the
    /// titlebar band.
    converted_top_edge: bool,
    /// Last sampled `(raw_rect, cursor)` used to coalesce duplicate timer/event work.
    last_observed_raw: Option<Rect>,
    last_observed_cursor: Option<(i32, i32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopEdgeCheck {
    /// Normal move/size gesture (not a top-edge conversion).
    Normal,
    /// This `MOVESIZESTART` is the synthetic `SC_MOVE | HTCAPTION` drag we just posted,
    /// carrying the pre-slip snapped visible rect so async slip revert never triggers
    /// a false `DragKind::Resize`.
    ConvertedGrab(Rect),
    /// We cancelled an accidental `HTTOP` resize and posted `SC_MOVE | HTCAPTION`;
    /// ignore this aborted `MOVESIZESTART` and wait for the replacement start.
    JustReissued,
}

impl ActiveDrag {
    fn unhook_location(&mut self) {
        if !self.location_hook.is_invalid() && !self.location_hook.0.is_null() {
            // SAFETY: `self.location_hook` was installed by this thread and unhooked once.
            unsafe {
                let _ = UnhookWinEvent(self.location_hook);
            }
            self.location_hook = HWINEVENTHOOK::default();
        }
    }
}

impl Drop for ActiveDrag {
    fn drop(&mut self) {
        self.unhook_location();
    }
}

struct MaxDragCandidate {
    hwnd: HWND,
    start_cursor: (i32, i32),
    maximized_rect: Rect,
    work_area: Rect,
    dpi: u32,
    drag_threshold: i32,
}

struct PendingHandoff {
    hwnd: HWND,
    untiled_rect: Rect,
    expires_at: Instant,
}

/// Recorded when the user clicks the very top `HTTOP` edge of a top-snapped
/// window so `on_move_size_start` converts the accidental top-edge resize into
/// a genuine caption grab instead of resizing and clobbering `untiled_store`.
struct PendingTopEdgeGrab {
    hwnd: HWND,
    snapped_rect: Rect,
    expires_at: Instant,
}

struct TrackerRuntime {
    config: DragTrackerConfig,
    untiled_store: Arc<UntiledStore>,
    tx: mpsc::Sender<DragEvent>,
    origin: Instant,
    active: Option<ActiveDrag>,
    poll_timer_id: usize,
    max_candidate: Option<MaxDragCandidate>,
    pending_handoff: Option<PendingHandoff>,
    pending_top_edge_grab: Option<PendingTopEdgeGrab>,
    converted_top_edge_until: Option<(HWND, Rect, Instant)>,
}

impl TrackerRuntime {
    fn new(
        config: DragTrackerConfig,
        untiled_store: Arc<UntiledStore>,
        tx: mpsc::Sender<DragEvent>,
    ) -> Self {
        Self {
            config,
            untiled_store,
            tx,
            origin: Instant::now(),
            active: None,
            poll_timer_id: 0,
            max_candidate: None,
            pending_handoff: None,
            pending_top_edge_grab: None,
            converted_top_edge_until: None,
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn start_poll_timer(&mut self) {
        if self.poll_timer_id == 0 {
            // SAFETY: Thread timer (`hwnd = NULL`) owned by `wws-mouse-drag`.
            let id = unsafe { SetTimer(HWND::default(), 0, DRAG_POLL_MS, None) };
            self.poll_timer_id = id;
        }
    }

    fn stop_poll_timer(&mut self) {
        if self.poll_timer_id != 0 {
            // SAFETY: Kills the thread timer created by `start_poll_timer`.
            unsafe {
                let _ = KillTimer(HWND::default(), self.poll_timer_id);
            }
            self.poll_timer_id = 0;
        }
    }

    fn drain_win_events(&mut self) {
        loop {
            let next = RAW_WIN_EVENTS.with(|q| q.borrow_mut().pop_front());
            let Some(ev) = next else {
                break;
            };
            match ev.event {
                EVENT_SYSTEM_MOVESIZESTART => self.on_move_size_start(ev.hwnd),
                EVENT_OBJECT_LOCATIONCHANGE => self.on_location_change(ev.hwnd),
                EVENT_SYSTEM_MOVESIZEEND => self.on_move_size_end(ev.hwnd, false),
                EVENT_OBJECT_DESTROY => self.on_window_destroy(ev.hwnd),
                _ => {}
            }
        }
    }

    /// Converts an accidental `HTTOP` top-edge resize on a top-snapped window
    /// into a native caption move (`SC_MOVE | HTCAPTION`) so grabbing at `y = 0`
    /// drags & untiles back to the saved floating size instead of resizing the
    /// top edge and overwriting the default size.
    fn try_convert_top_edge_resize_to_grab(
        &mut self,
        hwnd: HWND,
        vis: Rect,
        cursor: (i32, i32),
        dpi: u32,
        started_maximized: bool,
    ) -> TopEdgeCheck {
        // Guard against re-intercepting the `SC_MOVE | HTCAPTION` we just posted,
        // and signal `on_move_size_start` to mark the new drag as `converted_top_edge`
        // while tolerating any async slip-revert size restoration back to `snapped_rect`.
        if let Some((conv_hwnd, snapped_rect, until)) = self.converted_top_edge_until {
            if conv_hwnd == hwnd && Instant::now() <= until {
                self.converted_top_edge_until = None;
                self.clear_pending_top_edge();
                return TopEdgeCheck::ConvertedGrab(snapped_rect);
            }
            if Instant::now() > until {
                self.converted_top_edge_until = None;
            }
        }

        if started_maximized || !primary_mouse_button_down() {
            return TopEdgeCheck::Normal;
        }

        let work_area = monitor_for_window(hwnd).map(|m| m.work_area).unwrap_or(vis);
        let upper_drag_band = work_area.top() + scale_px_for_dpi(80, dpi).max(48);

        let matched_pending = self.pending_top_edge_grab.take().filter(|g| {
            g.hwnd == hwnd
                && Instant::now() <= g.expires_at
                && cursor.1 >= g.snapped_rect.top().min(work_area.top())
                && cursor.1 <= upper_drag_band
        });
        if matched_pending.is_some() {
            WATCHING_TOP_EDGE_UP.store(false, Ordering::Relaxed);
        }

        let snapped_rect = if let Some(pending) = matched_pending {
            pending.snapped_rect
        } else {
            // Fallback in case `MOVESIZESTART` arrived before `WM_DRAG_MOUSE_DOWN`.
            if self.untiled_store.get(hwnd).is_none() {
                return TopEdgeCheck::Normal;
            }
            if !is_in_top_edge_snap_strip(vis, work_area, cursor.1, dpi) {
                return TopEdgeCheck::Normal;
            }
            if nchittest_safe(hwnd, cursor.0, cursor.1) != Some(HTTOP as isize) {
                return TopEdgeCheck::Normal;
            }
            vis
        };

        // Bail cleanly if the target did not confirm `WM_CANCELMODE` within the timeout:
        // preserve the user's ongoing gesture and avoid posting a stray `SC_MOVE` or
        // blocking the tracker thread on an unresponsive target.
        if !cancel_modal_mode_safe(hwnd) {
            return TopEdgeCheck::Normal;
        }

        // If 1-2 px of top-edge resize slipped in before `WM_CANCELMODE`, snap
        // cleanly back to `snapped_rect` asynchronously so a stalled target can
        // never block tracker shutdown.
        if let Some(cur) = visible_rect(hwnd) {
            if !same_frame(cur, snapped_rect, 0) {
                let _ = set_window_visible_rect_async(hwnd, snapped_rect);
            }
        }

        if !primary_mouse_button_down() {
            // User already released the button after cancel; gesture ended cleanly.
            return TopEdgeCheck::JustReissued;
        }

        let post_cursor = cursor_pos().unwrap_or(cursor);
        if !post_native_caption_move(hwnd, post_cursor) {
            return TopEdgeCheck::Normal;
        }

        self.converted_top_edge_until = Some((
            hwnd,
            snapped_rect,
            Instant::now() + Duration::from_millis(TOP_EDGE_CONVERTED_GUARD_MS),
        ));
        WATCHING_TOP_EDGE_UP.store(true, Ordering::Relaxed);
        TopEdgeCheck::JustReissued
    }

    fn on_move_size_start(&mut self, hwnd: HWND) {
        if let Some(active) = self.active.as_mut() {
            if active.hwnd == hwnd {
                if let Some(until) = active.reanchoring_until {
                    if Instant::now() <= until {
                        active.reanchoring_until = None;
                        active.button_released_at = None;
                        return;
                    }
                }
            }
            let prev = active.hwnd;
            self.on_move_size_end(prev, true);
        }

        self.clear_max_candidate();

        if is_borderless_fullscreen(hwnd)
            || !is_snappable(hwnd)
            || (!is_maximized(hwnd) && !is_resizable(hwnd))
            || is_foreground_elevated_inaccessible(hwnd)
        {
            return;
        }

        let Some(vis) = visible_rect(hwnd) else {
            return;
        };
        let cursor = cursor_pos().unwrap_or((vis.x + vis.width / 2, vis.y + 12));
        let dpi = dpi_for_window(hwnd);
        let started_maximized = is_maximized(hwnd);

        // If the user grabbed the very top `HTTOP` edge of a top-snapped window,
        // convert the unwanted top-edge resize into a normal caption move.
        let converted_snapped_rect = match self.try_convert_top_edge_resize_to_grab(
            hwnd,
            vis,
            cursor,
            dpi,
            started_maximized,
        ) {
            TopEdgeCheck::JustReissued => return,
            TopEdgeCheck::ConvertedGrab(snapped) => Some(snapped),
            TopEdgeCheck::Normal => None,
        };
        let converted_top_edge = converted_snapped_rect.is_some();
        let initial_vis = converted_snapped_rect.unwrap_or(vis);
        self.clear_pending_top_edge();

        let raw = raw_rect(hwnd).unwrap_or(initial_vis);
        let mut classifier = MoveResizeClassifier::with_maximized(raw, dpi, started_maximized);
        if let Some(snapped_rect) = converted_snapped_rect {
            // If `set_window_visible_rect_async` is still reverting a >3 px top-edge
            // slip in flight, allow the restored `snapped_rect` raw size so the
            // async completion never misclassifies this converted grab as a resize.
            let insets = frame_insets(hwnd);
            let snapped_raw = compensate_for_insets(snapped_rect, insets);
            classifier.allow_snapback_size(snapped_raw.size());
        }
        let monitors = enumerate_monitors();

        // Check if this MOVESIZESTART immediately followed our drag-from-maximize restore.
        let mut preserved_untiled = None;
        let mut untiled_already = false;
        if let Some(handoff) = self.pending_handoff.take() {
            if handoff.hwnd == hwnd && Instant::now() <= handoff.expires_at {
                preserved_untiled = Some(handoff.untiled_rect);
                untiled_already = true;
            }
        }

        if started_maximized && preserved_untiled.is_none() {
            let work_area = monitor_for_window(hwnd).map(|m| m.work_area).unwrap_or(vis);
            let saved = if let Some(stored) = self.untiled_store.take(hwnd) {
                let _ = sync_maximized_normal_rect(hwnd, stored, work_area);
                stored
            } else {
                fallback_normal_rect(hwnd, work_area)
            };
            preserved_untiled = Some(saved);
            untiled_already = true;
        }

        let untile_candidate = if untiled_already {
            None
        } else {
            self.untiled_store
                .get(hwnd)
                .filter(|saved| !same_size(vis, *saved, DEFAULT_TOLERANCE))
        };

        let mut pid: u32 = 0;
        // SAFETY: `pid` is valid stack storage for `GetWindowThreadProcessId`.
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let location_hook = if pid != 0 {
            // SAFETY: Installs an out-of-context location hook scoped strictly to
            // the dragged window's `(pid, tid)`; unhooked in `ActiveDrag::drop`.
            unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_LOCATIONCHANGE,
                    EVENT_OBJECT_LOCATIONCHANGE,
                    None,
                    Some(win_event_proc),
                    pid,
                    tid,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            }
        } else {
            HWINEVENTHOOK::default()
        };

        let grab_offset = (cursor.0 - initial_vis.x, cursor.1 - initial_vis.y);
        let used_primary_button = primary_mouse_button_down() || untiled_already;

        self.active = Some(ActiveDrag {
            hwnd,
            initial_visible_rect: initial_vis,
            start_cursor: cursor,
            grab_offset,
            classifier,
            resize_emitted: false,
            untile_candidate,
            preserved_untiled_rect: preserved_untiled,
            untiled_in_this_drag: untiled_already,
            monitors,
            dwell: ZoneDwellTracker::new(),
            last_emitted_hit: None,
            cancelled: false,
            used_primary_button,
            button_released_at: None,
            location_hook,
            reanchoring_until: None,
            converted_top_edge,
            last_observed_raw: Some(raw),
            last_observed_cursor: Some(cursor),
        });

        self.start_poll_timer();
        let _ = self.tx.send(DragEvent::DragStarted {
            hwnd: hwnd_to_raw(hwnd),
            initial_rect: initial_vis,
        });
    }

    fn on_location_change(&mut self, hwnd: HWND) {
        let should_update = if let Some(active) = self.active.as_mut() {
            if active.hwnd != hwnd
                || !active.used_primary_button
                || active.button_released_at.is_some()
            {
                false
            } else {
                let reanchoring = active
                    .reanchoring_until
                    .is_some_and(|until| Instant::now() <= until);
                if !reanchoring && !primary_mouse_button_down() {
                    active.button_released_at = Some(Instant::now());
                    false
                } else {
                    true
                }
            }
        } else {
            false
        };
        if should_update {
            self.update_active_drag(false);
        }
    }

    fn on_poll_tick(&mut self) {
        let Some(active) = self.active.as_ref() else {
            self.stop_poll_timer();
            return;
        };
        let hwnd = active.hwnd;

        if !is_valid_window(hwnd) {
            self.on_move_size_end(hwnd, true);
            return;
        }

        if is_key_down(VK_ESCAPE.0) {
            if let Some(a) = self.active.as_mut() {
                if !a.cancelled {
                    a.cancelled = true;
                    a.dwell.reset();
                    if a.last_emitted_hit.take().is_some() {
                        let _ = self.tx.send(DragEvent::ZoneChanged {
                            hwnd: hwnd_to_raw(hwnd),
                            hit: None,
                            monitor: None,
                        });
                    }
                }
            }
            return;
        }

        let button_down = primary_mouse_button_down();
        let (should_force_end, freeze_updates) = if let Some(a) = self.active.as_mut() {
            if button_down {
                a.used_primary_button = true;
            }
            if !a.used_primary_button {
                (false, true)
            } else {
                let reanchoring = a
                    .reanchoring_until
                    .is_some_and(|until| Instant::now() <= until);
                if button_down || reanchoring {
                    a.button_released_at = None;
                    (false, false)
                } else {
                    let since = *a.button_released_at.get_or_insert_with(Instant::now);
                    let expired = since.elapsed() >= Duration::from_millis(RELEASE_GRACE_MS);
                    (expired, true)
                }
            }
        } else {
            (false, false)
        };

        if should_force_end {
            self.on_move_size_end(hwnd, false);
            return;
        }
        if freeze_updates {
            return;
        }

        self.update_active_drag(true);
    }

    fn update_active_drag(&mut self, from_timer: bool) {
        let now_ms = self.now_ms();
        let Some(cursor) = cursor_pos() else {
            return;
        };

        let (hwnd, is_move, needs_untile) = {
            let Some(active) = self.active.as_mut() else {
                return;
            };
            if active.cancelled {
                return;
            }
            let hwnd = active.hwnd;

            // Once already classified as a Move, if a timer tick sees unchanged
            // cursor position we only need to advance dwell timers (skipping
            // redundant `raw_rect`/`dpi_for_window`/`is_maximized` queries).
            let already_move = active.classifier.kind() == DragKind::Move;
            let cursor_unchanged = active.last_observed_cursor == Some(cursor);
            let skip_geom_sample =
                from_timer && already_move && cursor_unchanged && active.untiled_in_this_drag;

            let mut cached_dpi: Option<u32> = None;
            if !skip_geom_sample {
                if let Some(cur_raw) = raw_rect(hwnd) {
                    if !already_move || active.last_observed_raw != Some(cur_raw) {
                        active.last_observed_raw = Some(cur_raw);
                        let cur_dpi = dpi_for_window(hwnd);
                        cached_dpi = Some(cur_dpi);
                        let cur_max = is_maximized(hwnd);
                        let kind = active
                            .classifier
                            .observe_with_maximized(cur_raw, cur_dpi, cur_max);
                        if kind == DragKind::Resize && !active.resize_emitted {
                            active.resize_emitted = true;
                            active.untile_candidate = None;
                            active.dwell.reset();
                            self.untiled_store.remove(hwnd);
                            if active.last_emitted_hit.take().is_some() {
                                let _ = self.tx.send(DragEvent::ZoneChanged {
                                    hwnd: hwnd_to_raw(hwnd),
                                    hit: None,
                                    monitor: None,
                                });
                            }
                            let _ = self.tx.send(DragEvent::ResizeDetected {
                                hwnd: hwnd_to_raw(hwnd),
                            });
                        }
                    }
                }
            }
            active.last_observed_cursor = Some(cursor);

            if active.classifier.kind() != DragKind::Move {
                (hwnd, false, None)
            } else {
                let untile_info = if !active.untiled_in_this_drag {
                    if let Some(saved) = active.untile_candidate {
                        let dpi = cached_dpi.unwrap_or_else(|| dpi_for_window(hwnd));
                        let scaled_thresh =
                            scale_px_for_dpi(self.config.zones.drag_out_threshold_px, dpi);
                        if exceeded_drag_threshold(active.start_cursor, cursor, scaled_thresh) {
                            Some((
                                saved,
                                cursor,
                                active.initial_visible_rect,
                                active.grab_offset,
                                active.converted_top_edge,
                                dpi,
                            ))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                (hwnd, true, untile_info)
            }
        };

        if !is_move {
            return;
        }

        let live_cursor =
            if let Some((saved_untiled, c, initial_vis, grab_offset, converted_top_edge, dpi)) =
                needs_untile
            {
                self.perform_untile_on_drag_out(
                    hwnd,
                    saved_untiled,
                    c,
                    initial_vis,
                    grab_offset,
                    converted_top_edge,
                    dpi,
                );
                cursor_pos().unwrap_or(c)
            } else {
                cursor
            };

        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.classifier.kind() != DragKind::Move || active.cancelled {
            return;
        }

        let raw_hit = hit_test_zone(
            &active.monitors,
            live_cursor.0,
            live_cursor.1,
            &self.config.zones,
        );
        let settled_hit = active.dwell.update(raw_hit, now_ms, &self.config.zones);

        let changed = match (active.last_emitted_hit, settled_hit) {
            (None, None) => false,
            (Some(a), Some(b)) => a.monitor_idx != b.monitor_idx || a.zone != b.zone,
            _ => true,
        };

        if changed {
            active.last_emitted_hit = settled_hit;
            let monitor = settled_hit.and_then(|h| active.monitors.get(h.monitor_idx).copied());
            let _ = self.tx.send(DragEvent::ZoneChanged {
                hwnd: hwnd_to_raw(hwnd),
                hit: settled_hit,
                monitor,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn perform_untile_on_drag_out(
        &mut self,
        hwnd: HWND,
        saved_untiled: Rect,
        cursor: (i32, i32),
        initial_vis: Rect,
        grab_offset: (i32, i32),
        converted_top_edge: bool,
        dpi: u32,
    ) {
        let effective_grab = effective_untile_grab_offset(grab_offset, converted_top_edge, dpi);
        let restored =
            restore_rect_under_cursor(cursor, initial_vis, saved_untiled, Some(effective_grab));

        let _ = self.untiled_store.take(hwnd);

        let cur_vis = visible_rect(hwnd).unwrap_or(initial_vis);
        let cur_raw_before = raw_rect(hwnd);

        // Converted top-edge grabs began on `HTTOP`, so hit-testing the border
        // would still return `HTTOP`; treat them as caption drags so we cleanly
        // cancel the old `SC_MOVE` loop, place the restored titlebar under the
        // cursor, and re-anchor native caption movement.
        let is_caption = converted_top_edge
            || nchittest_safe(hwnd, cursor.0, cursor.1) == Some(HTCAPTION as isize)
            || nchittest_safe(hwnd, cur_vis.x + grab_offset.0, cur_vis.y + grab_offset.1)
                == Some(HTCAPTION as isize);

        let insets_before = frame_insets(hwnd);
        let expected_raw_size = Size::new(
            restored.width + insets_before.left + insets_before.right,
            restored.height + insets_before.top + insets_before.bottom,
        );
        if let Some(active) = self.active.as_mut() {
            active.untiled_in_this_drag = true;
            active.untile_candidate = None;
            active.preserved_untiled_rect = Some(saved_untiled);
            if let Some(prev_raw) = cur_raw_before {
                active.classifier.allow_snapback_size(prev_raw.size());
            }
            active.classifier.expect_size(expected_raw_size);
            if is_caption {
                active.reanchoring_until =
                    Some(Instant::now() + Duration::from_millis(REANCHOR_WINDOW_MS));
            }
        }

        let cancel_ok = if is_caption {
            cancel_modal_mode_safe(hwnd)
        } else {
            false
        };

        let live_cursor = cursor_pos().unwrap_or(cursor);
        let mut actual = set_window_visible_rect(hwnd, restored).unwrap_or(restored);
        if is_caption && cancel_ok {
            actual = adjust_restored_rect_for_caption(hwnd, actual, live_cursor, dpi);
        }
        if let Some(raw_after) = raw_rect(hwnd) {
            if let Some(active) = self.active.as_mut() {
                active.classifier.expect_size(raw_after.size());
            }
        }

        if is_caption && cancel_ok && primary_mouse_button_down() {
            let post_cursor = cursor_pos().unwrap_or(live_cursor);
            let _ = post_native_caption_move(hwnd, post_cursor);
        }

        let _ = self.tx.send(DragEvent::Untiled {
            hwnd: hwnd_to_raw(hwnd),
            restored_rect: actual,
        });
    }

    fn on_move_size_end(&mut self, hwnd: HWND, force_cancel: bool) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if active.hwnd != hwnd {
            return;
        }
        if !force_cancel {
            if let Some(until) = active.reanchoring_until {
                if Instant::now() <= until {
                    return;
                }
            }
        }

        let Some(mut finished) = self.active.take() else {
            return;
        };
        finished.unhook_location();
        self.stop_poll_timer();

        if let Some(cur_raw) = raw_rect(hwnd) {
            let cur_dpi = dpi_for_window(hwnd);
            let cur_max = is_maximized(hwnd);
            finished
                .classifier
                .observe_with_maximized(cur_raw, cur_dpi, cur_max);
        }

        let is_move = finished.classifier.kind() == DragKind::Move;
        let was_resize = finished.classifier.kind() == DragKind::Resize;
        let cancelled = force_cancel || finished.cancelled;

        let final_hit = if is_move && !cancelled && finished.used_primary_button {
            if let Some(cursor) = cursor_pos() {
                let raw = hit_test_zone(&finished.monitors, cursor.0, cursor.1, &self.config.zones);
                resolve_release_hit(
                    raw,
                    finished.last_emitted_hit,
                    &mut finished.dwell,
                    self.now_ms(),
                    &self.config.zones,
                )
            } else {
                finished
                    .last_emitted_hit
                    .or_else(|| finished.dwell.active())
            }
        } else {
            None
        };

        let monitor = final_hit.and_then(|h| finished.monitors.get(h.monitor_idx).copied());
        let final_rect = visible_rect(hwnd).unwrap_or(finished.initial_visible_rect);

        let _ = self.tx.send(DragEvent::DragEnded {
            hwnd: hwnd_to_raw(hwnd),
            initial_rect: finished.initial_visible_rect,
            final_rect,
            preserved_untiled_rect: finished.preserved_untiled_rect,
            active_hit: final_hit,
            monitor,
            was_resize,
            cancelled,
        });
    }

    fn on_window_destroy(&mut self, hwnd: HWND) {
        let mut was_tracked = false;
        if self.active.as_ref().is_some_and(|a| a.hwnd == hwnd) {
            was_tracked = true;
            self.on_move_size_end(hwnd, true);
        }
        if self.max_candidate.as_ref().is_some_and(|c| c.hwnd == hwnd) {
            was_tracked = true;
            self.clear_max_candidate();
        }
        if self
            .pending_top_edge_grab
            .as_ref()
            .is_some_and(|g| g.hwnd == hwnd)
        {
            was_tracked = true;
            self.clear_pending_top_edge();
        }
        if self
            .converted_top_edge_until
            .is_some_and(|(h, _, _)| h == hwnd)
        {
            self.converted_top_edge_until = None;
        }
        if self.untiled_store.take(hwnd).is_some() {
            was_tracked = true;
        }
        // Only wake downstream controller & main threads for windows we actually
        // tracked, avoiding desktop-wide tooltip/menu/popup destroy storms.
        if was_tracked {
            let _ = self.tx.send(DragEvent::WindowDestroyed {
                hwnd: hwnd_to_raw(hwnd),
            });
        }
    }

    // --- Drag-from-maximize & top-edge snapped grab (off-hook, on tracker thread) ---

    fn clear_max_candidate(&mut self) {
        self.max_candidate = None;
        WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
    }

    fn clear_pending_top_edge(&mut self) {
        self.pending_top_edge_grab = None;
        if self.converted_top_edge_until.is_none() {
            WATCHING_TOP_EDGE_UP.store(false, Ordering::Relaxed);
        }
    }

    fn on_mouse_down(&mut self, x: i32, y: i32) {
        self.clear_max_candidate();
        self.clear_pending_top_edge();
        if self.active.is_some() {
            self.converted_top_edge_until = None;
            return;
        }

        // SAFETY: `WindowFromPoint` and `GetAncestor` are read-only Win32 hit-test queries.
        let raw_hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
        if raw_hwnd.0.is_null() {
            self.converted_top_edge_until = None;
            return;
        }
        // SAFETY: `raw_hwnd` is non-null; `GetAncestor(..., GA_ROOT)` resolves its top-level owner.
        let hwnd = unsafe { GetAncestor(raw_hwnd, GA_ROOT) };
        if hwnd.0.is_null() {
            self.converted_top_edge_until = None;
            return;
        }

        // If `MOVESIZESTART` arrived before this `WM_DRAG_MOUSE_DOWN` and our fallback
        // already converted the top-edge resize for `hwnd`, preserve the unexpired
        // conversion guard and do not re-arm `pending_top_edge_grab`.
        if let Some((conv_hwnd, _, until)) = self.converted_top_edge_until {
            if conv_hwnd == hwnd && Instant::now() <= until {
                return;
            }
            self.converted_top_edge_until = None;
        }

        let maximized = is_maximized(hwnd);
        let saved_floating = self.untiled_store.get(hwnd);

        // Fast bail-out: only maximized windows (when drag-from-maximize is enabled)
        // or tracked snapped windows need inspection.
        if (!maximized || !self.config.enable_drag_from_maximize) && saved_floating.is_none() {
            return;
        }

        let Some(vis) = visible_rect(hwnd) else {
            return;
        };
        let dpi = dpi_for_window(hwnd);

        if maximized && self.config.enable_drag_from_maximize {
            // Fast titlebar-band check BEFORE `is_snappable`, `OpenProcess`, or `WM_NCHITTEST`
            // so clicks inside maximized browsers/videos bail out in ~2 fast local syscalls.
            let titlebar_band = scale_px_for_dpi(96, dpi);
            if y < vis.y || y > vis.y + titlebar_band {
                return;
            }
            if is_borderless_fullscreen(hwnd)
                || !is_snappable(hwnd)
                || is_foreground_elevated_inaccessible(hwnd)
            {
                return;
            }

            let work_area = monitor_for_window(hwnd).map(|m| m.work_area).unwrap_or(vis);

            // Hit-test BEFORE repairing `rcNormalPosition` so normal `HTCLIENT`
            // clicks (e.g. double-clicking YouTube video content near the top of
            // the screen) never race `SetWindowPlacement(SW_SHOWMAXIMIZED)` into
            // a fullscreen-exit transition. Bail immediately if the root window
            // timed out (`None`) so a hung window never blocks on `SetWindowPlacement`.
            let Some(ht_root_val) = nchittest_safe(hwnd, x, y) else {
                return;
            };
            let ht_root = Some(ht_root_val);
            let ht_raw = if raw_hwnd != hwnd
                && ht_root_val != HTCAPTION as isize
                && ht_root_val != HTMAXBUTTON as isize
            {
                nchittest_safe(raw_hwnd, x, y)
            } else {
                None
            };

            if let Some(floating) = saved_floating {
                if should_sync_maximized_restore_on_click(vis, x, y, dpi, ht_root, ht_raw) {
                    let _ = sync_maximized_normal_rect(hwnd, floating, work_area);
                }
            }

            let is_caption =
                ht_root == Some(HTCAPTION as isize) || ht_raw == Some(HTCAPTION as isize);
            if !is_caption || !primary_mouse_button_down() {
                return;
            }

            // Precompute drag threshold once while arming rather than querying
            // `GetSystemMetrics` on every mouse-move event.
            // SAFETY: `GetSystemMetrics` is a pure read-only Win32 query.
            let sys_drag = unsafe { GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG)) };
            let scaled_cfg = scale_px_for_dpi(self.config.zones.drag_out_threshold_px, dpi);
            let drag_threshold = sys_drag.max(scaled_cfg).max(4);

            self.max_candidate = Some(MaxDragCandidate {
                hwnd,
                start_cursor: (x, y),
                maximized_rect: vis,
                work_area,
                dpi,
                drag_threshold,
            });
            WATCHING_MAX_DRAG.store(true, Ordering::Relaxed);
        } else if !maximized && saved_floating.is_some() {
            // Non-maximized snapped window: check whether the user clicked the
            // very top `HTTOP` edge of a top-snapped window (e.g. Top half)
            // expecting to grab it rather than resize its top edge downward.
            let work_area = monitor_for_window(hwnd).map(|m| m.work_area).unwrap_or(vis);
            if !is_in_top_edge_snap_strip(vis, work_area, y, dpi) {
                return;
            }
            if is_borderless_fullscreen(hwnd)
                || !is_snappable(hwnd)
                || is_foreground_elevated_inaccessible(hwnd)
            {
                return;
            }
            let is_top_edge = nchittest_safe(hwnd, x, y) == Some(HTTOP as isize)
                || (raw_hwnd != hwnd && nchittest_safe(raw_hwnd, x, y) == Some(HTTOP as isize));
            if is_top_edge && primary_mouse_button_down() {
                self.pending_top_edge_grab = Some(PendingTopEdgeGrab {
                    hwnd,
                    snapped_rect: vis,
                    expires_at: Instant::now() + Duration::from_millis(TOP_EDGE_GRAB_WINDOW_MS),
                });
                WATCHING_TOP_EDGE_UP.store(true, Ordering::Relaxed);
            }
        }
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        let Some(cand) = self.max_candidate.as_ref() else {
            WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
            return;
        };

        if !primary_mouse_button_down() || !is_valid_window(cand.hwnd) || !is_maximized(cand.hwnd) {
            self.clear_max_candidate();
            return;
        }

        if !exceeded_drag_threshold(cand.start_cursor, (x, y), cand.drag_threshold) {
            return;
        }

        let Some(cand) = self.max_candidate.take() else {
            return;
        };
        WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);

        let untiled_rect = self
            .untiled_store
            .take(cand.hwnd)
            .unwrap_or_else(|| fallback_normal_rect(cand.hwnd, cand.work_area));
        let min_caption_y = scale_px_for_dpi(14, cand.dpi);
        let max_caption_y = (untiled_rect.height / 4).max(min_caption_y).max(1);
        let raw_grab_y = cand.start_cursor.1 - cand.maximized_rect.y;
        let grab_offset = (
            cand.start_cursor.0 - cand.maximized_rect.x,
            raw_grab_y.clamp(min_caption_y, max_caption_y),
        );
        let restored =
            restore_rect_under_cursor((x, y), cand.maximized_rect, untiled_rect, Some(grab_offset));

        cancel_modal_mode_safe(cand.hwnd);
        {
            let _guard = TransitionGuard::new(cand.hwnd);
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            // SAFETY: `wp.length` matches `size_of::<WINDOWPLACEMENT>()` on stack storage.
            if unsafe { GetWindowPlacement(cand.hwnd, &mut wp) }.is_ok() {
                let mut est_insets = frame_insets(cand.hwnd);
                est_insets.top = 0;
                let est_raw = compensate_for_insets(restored, est_insets);
                wp.rcNormalPosition = screen_to_workspace_rect(est_raw);
                wp.showCmd = SW_SHOWNORMAL.0 as u32;
                // SAFETY: `wp` holds valid placement data for `cand.hwnd`.
                let _ = unsafe { SetWindowPlacement(cand.hwnd, &wp) };
            }
            if is_maximized(cand.hwnd) {
                // SAFETY: `ShowWindow(SW_RESTORE)` unmaximizes the validated target window.
                unsafe {
                    let _ = ShowWindow(cand.hwnd, SW_RESTORE);
                }
            }
            let _ = set_window_visible_rect(cand.hwnd, restored);
        }

        let live_cursor = cursor_pos().unwrap_or((x, y));
        let actual = visible_rect(cand.hwnd).unwrap_or(restored);
        let actual = adjust_restored_rect_for_caption(cand.hwnd, actual, live_cursor, cand.dpi);
        self.pending_handoff = Some(PendingHandoff {
            hwnd: cand.hwnd,
            untiled_rect,
            expires_at: Instant::now() + Duration::from_millis(MAX_DRAG_HANDOFF_MS),
        });

        let _ = self.tx.send(DragEvent::Untiled {
            hwnd: hwnd_to_raw(cand.hwnd),
            restored_rect: actual,
        });

        if primary_mouse_button_down() {
            let post_cursor = cursor_pos().unwrap_or(live_cursor);
            let _ = post_native_caption_move(cand.hwnd, post_cursor);
        }
    }

    fn on_mouse_up(&mut self) {
        self.clear_max_candidate();
        self.converted_top_edge_until = None;
        self.clear_pending_top_edge();
    }

    fn shutdown(&mut self) {
        self.clear_max_candidate();
        self.converted_top_edge_until = None;
        self.clear_pending_top_edge();
        if let Some(mut active) = self.active.take() {
            active.unhook_location();
        }
        self.stop_poll_timer();
    }
}

fn run_tracker_thread(
    config: DragTrackerConfig,
    untiled_store: Arc<UntiledStore>,
    tx: mpsc::Sender<DragEvent>,
    ready_tx: &mpsc::Sender<Result<u32, String>>,
) {
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };

    let mut dummy = MSG::default();
    // SAFETY: `PeekMessageW(..., PM_NOREMOVE)` forces creation of this thread's message queue.
    unsafe {
        let _ = PeekMessageW(&mut dummy, HWND::default(), 0, 0, PM_NOREMOVE);
    }

    RAW_WIN_EVENTS.with(|q| q.borrow_mut().clear());
    TRACKER_TARGET_TID.store(tid, Ordering::Release);
    WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
    WATCHING_TOP_EDGE_UP.store(false, Ordering::Relaxed);

    // SAFETY: Out-of-context WinEvent hook invoking `win_event_proc` on this thread's loop.
    let hook_movesize = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_MOVESIZESTART,
            EVENT_SYSTEM_MOVESIZEEND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook_movesize.is_invalid() || hook_movesize.0.is_null() {
        TRACKER_TARGET_TID.store(0, Ordering::Release);
        let _ = ready_tx.send(Err(
            "SetWinEventHook(MOVESIZESTART..MOVESIZEEND) failed".to_string()
        ));
        return;
    }

    // SAFETY: Out-of-context destroy hook invoking `win_event_proc` on this thread's loop.
    let hook_destroy = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_DESTROY,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    // Host `WH_MOUSE_LL` on its OWN dedicated minimal message-loop thread so
    // cross-process IPC on `wws-mouse-drag` can never block OS mouse input.
    // Always installed while mouse snapping is active so top-edge grab detection
    // works even when `--keep-win-arranging` disables drag-from-maximize.
    let _mouse_ll_guard = MouseLlHookGuard::start();

    let _ = ready_tx.send(Ok(tid));

    let mut runtime = TrackerRuntime::new(config, untiled_store, tx);
    let mut msg = MSG::default();
    loop {
        // SAFETY: Standard blocking Win32 thread message loop with valid stack `MSG`.
        let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if ret.0 <= 0 {
            break;
        }

        match msg.message {
            WM_WINEVENT_WAKE => {}
            WM_TIMER if msg.wParam.0 == runtime.poll_timer_id && runtime.poll_timer_id != 0 => {
                runtime.on_poll_tick();
            }
            WM_DRAG_MOUSE_DOWN => {
                let (x, y) = unpack_lparam(msg.lParam);
                runtime.on_mouse_down(x, y);
            }
            WM_DRAG_MOUSE_MOVE => {
                let (x, y) = unpack_lparam(msg.lParam);
                runtime.on_mouse_move(x, y);
            }
            WM_DRAG_MOUSE_UP => {
                runtime.on_mouse_up();
            }
            // SAFETY: `msg` was populated by `GetMessageW` on this thread.
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }

        runtime.drain_win_events();
    }

    runtime.shutdown();
    WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
    TRACKER_TARGET_TID.store(0, Ordering::Release);
    drop(_mouse_ll_guard);
    RAW_WIN_EVENTS.with(|q| q.borrow_mut().clear());

    // SAFETY: Unhooking our owned WinEvent hooks before thread exit.
    unsafe {
        if !hook_destroy.is_invalid() && !hook_destroy.0.is_null() {
            let _ = UnhookWinEvent(hook_destroy);
        }
        let _ = UnhookWinEvent(hook_movesize);
    }
}
