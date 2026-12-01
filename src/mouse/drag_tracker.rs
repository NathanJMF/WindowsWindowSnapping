//! Interactive mouse window drag detection, move-vs-resize classification,
//! edge/corner snap hit-testing, untile-on-drag-out, and optional drag-from-maximize.
//!
//! Uses only documented Win32 APIs:
//! - `SetWinEventHook` (`EVENT_SYSTEM_MOVESIZESTART`, `EVENT_OBJECT_LOCATIONCHANGE`,
//!   `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_OBJECT_DESTROY`)
//! - Optional `SetWindowsHookExW(WH_MOUSE_LL)` + off-hook `SendMessageTimeoutW(WM_NCHITTEST)`
//!   for drag-from-maximize when `WindowArrangementActive=0` (`full_disable_snap`).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetAncestor, GetCursorPos, GetMessageW, GetSystemMetrics,
    GetWindowPlacement, GetWindowThreadProcessId, KillTimer, PeekMessageW, PostMessageW,
    PostThreadMessageW, SendMessageTimeoutW, SetTimer, SetWindowPlacement, SetWindowsHookExW,
    ShowWindow, TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, CHILDID_SELF,
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_MOVESIZEEND,
    EVENT_SYSTEM_MOVESIZESTART, GA_ROOT, HHOOK, HTCAPTION, MSG, MSLLHOOKSTRUCT, OBJID_WINDOW,
    PM_NOREMOVE, SC_MOVE, SMTO_ABORTIFHUNG, SMTO_NORMAL, SM_CXDRAG, SM_CYDRAG, SW_RESTORE,
    SW_SHOWNORMAL, WH_MOUSE_LL, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    WM_APP, WM_CANCELMODE, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_QUIT,
    WM_SYSCOMMAND, WM_TIMER,
};

use crate::core::geometry::{same_size, Rect, Size, DEFAULT_TOLERANCE};
use crate::core::monitor::MonitorRect;
use crate::core::mouse_zones::{
    exceeded_drag_threshold, hit_test_zone, restore_rect_under_cursor, ZoneConfig,
    ZoneDwellTracker, ZoneHit,
};
use crate::win32::dpi::{dpi_for_window, enumerate_monitors, primary_monitor};
use crate::win32::window::{
    compensate_for_insets, frame_insets, is_foreground_elevated_inaccessible, is_maximized,
    is_resizable, is_snappable, is_valid_window, normal_rect, raw_rect, set_window_visible_rect,
    sync_maximized_normal_rect, visible_rect, TransitionGuard,
};

/// Poll interval (ms) while a drag is active so shared-edge dwell fires even
/// when the cursor is held stationary, and Escape/release safety nets run.
const DRAG_POLL_MS: u32 = 16;
/// Grace period (ms) when `VK_LBUTTON` appears released before assuming a
/// missed `EVENT_SYSTEM_MOVESIZEEND`.
const RELEASE_GRACE_MS: u64 = 150;
/// Timeout (ms) for off-hook `SendMessageTimeoutW(WM_NCHITTEST)`.
const NCHITTEST_TIMEOUT_MS: u32 = 50;
/// Window during which a synthetic `MOVESIZEEND`/`MOVESIZESTART` from
/// proportional untile re-anchoring is folded into the ongoing drag.
const REANCHOR_WINDOW_MS: u64 = 250;
/// Window during which a drag-from-maximize restore hands its preserved
/// `untiled_rect` to the immediately following `MOVESIZESTART`.
const MAX_DRAG_HANDOFF_MS: u64 = 600;

/// Custom thread messages posted from the lightweight `WH_MOUSE_LL` and
/// `SetWinEventHook` callbacks to the drag-tracker message loop.
const WM_DRAG_MOUSE_DOWN: u32 = WM_APP + 0x51;
const WM_DRAG_MOUSE_MOVE: u32 = WM_APP + 0x52;
const WM_DRAG_MOUSE_UP: u32 = WM_APP + 0x53;
/// Wakes `GetMessageW` when `win_event_proc` (invoked *inside* `GetMessageW`
/// for `WINEVENT_OUTOFCONTEXT` hooks) enqueues events into `RAW_WIN_EVENTS`.
const WM_WINEVENT_WAKE: u32 = WM_APP + 0x54;

/// Fast-path atomic flag so `WH_MOUSE_LL` returns in ~10 ns on normal mouse moves.
static WATCHING_MAX_DRAG: AtomicBool = AtomicBool::new(false);

/// Configuration for [`DragTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragTrackerConfig {
    pub zones: ZoneConfig,
    /// Enable custom `WH_MOUSE_LL` + `WM_NCHITTEST(HTCAPTION)` drag-from-maximize
    /// when `WindowArrangementActive=0` (`full_disable_snap`, the default) disables
    /// Windows' native drag-from-maximize.
    pub enable_drag_from_maximize: bool,
}

impl Default for DragTrackerConfig {
    fn default() -> Self {
        Self {
            zones: ZoneConfig::default(),
            enable_drag_from_maximize: true,
        }
    }
}

/// Thread-safe per-window store of saved floating (`untiled_rect`) geometries
/// for tiled/snapped windows so dragging them out restores their pre-snap size.
#[derive(Debug, Default)]
pub struct UntiledStore {
    inner: Mutex<HashMap<isize, Rect>>,
}

impl UntiledStore {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    fn key(hwnd: HWND) -> isize {
        hwnd.0 as isize
    }

    /// Saves or overwrites the `untiled_rect` for `hwnd`.
    pub fn record(&self, hwnd: HWND, rect: Rect) {
        if rect.is_empty() || hwnd.0.is_null() {
            return;
        }
        if let Ok(mut map) = self.inner.lock() {
            map.insert(Self::key(hwnd), rect);
        }
    }

    /// Saves `untiled_rect` only if `hwnd` does not already have one recorded
    /// (preserves the original floating size across chained snaps).
    pub fn record_if_absent(&self, hwnd: HWND, rect: Rect) {
        if rect.is_empty() || hwnd.0.is_null() {
            return;
        }
        if let Ok(mut map) = self.inner.lock() {
            map.entry(Self::key(hwnd)).or_insert(rect);
        }
    }

    /// Returns the saved `untiled_rect` for `hwnd`, if any.
    pub fn get(&self, hwnd: HWND) -> Option<Rect> {
        self.inner
            .lock()
            .ok()
            .and_then(|map| map.get(&Self::key(hwnd)).copied())
    }

    /// Removes and returns the saved `untiled_rect` for `hwnd`.
    pub fn take(&self, hwnd: HWND) -> Option<Rect> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&Self::key(hwnd)))
    }

    /// Clears any saved `untiled_rect` for `hwnd`.
    pub fn remove(&self, hwnd: HWND) {
        let _ = self.take(hwnd);
    }

    /// Clears all tracked windows.
    pub fn clear(&self) {
        if let Ok(mut map) = self.inner.lock() {
            map.clear();
        }
    }
}

/// Classification of an interactive move/size loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// Not yet moved or resized beyond jitter tolerance.
    Pending,
    /// Interactive window move drag (eligible for snap zones and untile-on-drag-out).
    Move,
    /// Interactive window resize drag (resets snap state, never triggers snap zones).
    Resize,
}

/// Pure, DPI-aware classifier distinguishing interactive moves from resizes
/// across Win32, Chromium/Electron custom titlebars, UWP, and Qt windows.
#[derive(Debug, Clone, Copy)]
pub struct MoveResizeClassifier {
    initial_rect: Rect,
    expected_size: Size,
    /// Optional pre-untile size tolerated during an untiled move drag so an
    /// in-flight `LOCATIONCHANGE` from the old `SC_MOVE` loop (or a custom app
    /// that could not be re-anchored via `WM_NCHITTEST(HTCAPTION)`) is never
    /// misclassified as a manual user resize.
    snapback_size: Option<Size>,
    /// True while the window is still maximized after starting a drag while
    /// maximized (e.g. under `--keep-win-arranging`). When Windows natively
    /// unmaximizes the window mid-drag (`true -> false`), the restored size is
    /// adopted as `expected_size` and classified as `DragKind::Move`.
    was_maximized: bool,
    last_dpi: u32,
    kind: DragKind,
}

impl MoveResizeClassifier {
    pub fn new(initial_rect: Rect, initial_dpi: u32) -> Self {
        Self::with_maximized(initial_rect, initial_dpi, false)
    }

    pub fn with_maximized(initial_rect: Rect, initial_dpi: u32, started_maximized: bool) -> Self {
        Self {
            initial_rect,
            expected_size: initial_rect.size(),
            snapback_size: None,
            was_maximized: started_maximized,
            last_dpi: initial_dpi,
            kind: DragKind::Pending,
        }
    }

    pub fn kind(&self) -> DragKind {
        self.kind
    }

    /// Updates the expected window size (called immediately before we apply an
    /// untile-on-drag-out resize so our own restore is never mistaken for a
    /// user resize).
    pub fn expect_size(&mut self, size: Size) {
        self.expected_size = size;
    }

    /// Records the pre-untile snapped window size as a tolerated snapback size
    /// for the remainder of this move drag.
    pub fn allow_snapback_size(&mut self, size: Size) {
        self.snapback_size = Some(size);
    }

    /// Feeds the latest window rectangle and DPI, returning the updated [`DragKind`].
    pub fn observe(&mut self, current_rect: Rect, current_dpi: u32) -> DragKind {
        self.observe_with_maximized(current_rect, current_dpi, self.was_maximized)
    }

    /// Feeds the latest window rectangle, DPI, and live maximized state,
    /// returning the updated [`DragKind`].
    pub fn observe_with_maximized(
        &mut self,
        current_rect: Rect,
        current_dpi: u32,
        is_currently_maximized: bool,
    ) -> DragKind {
        if self.kind == DragKind::Resize {
            return DragKind::Resize;
        }

        // Native Windows drag-from-maximize (`WindowArrangementActive=1`) starts
        // MOVESIZESTART while maximized and unmaximizes the window ~20-40ms later.
        // Adopt the restored dimensions as a Move instead of misclassifying as Resize.
        if self.was_maximized && !is_currently_maximized {
            self.was_maximized = false;
            self.snapback_size = Some(self.expected_size);
            self.expected_size = current_rect.size();
            if current_dpi != 0 {
                self.last_dpi = current_dpi;
            }
            self.kind = DragKind::Move;
            return self.kind;
        }

        // Cross-monitor DPI transitions trigger WM_DPICHANGED which rescales
        // width/height during a pure move drag — adopt the rescaled size rather
        // than misclassifying the drag as a resize.
        if current_dpi != 0 && self.last_dpi != 0 && current_dpi != self.last_dpi {
            self.last_dpi = current_dpi;
            self.expected_size = current_rect.size();
            self.snapback_size = None;
            if current_rect.x != self.initial_rect.x || current_rect.y != self.initial_rect.y {
                self.kind = DragKind::Move;
            }
            return self.kind;
        }

        let matches_size = |target: Size| -> bool {
            (current_rect.width - target.width).abs() <= DEFAULT_TOLERANCE
                && (current_rect.height - target.height).abs() <= DEFAULT_TOLERANCE
        };

        let size_expected =
            matches_size(self.expected_size) || self.snapback_size.is_some_and(matches_size);

        if !size_expected {
            self.kind = DragKind::Resize;
        } else if current_rect.x != self.initial_rect.x || current_rect.y != self.initial_rect.y {
            self.kind = DragKind::Move;
        }

        self.kind
    }
}

/// Converts a Win32 [`HWND`] into a `Send`-safe integer handle representation.
#[inline]
pub fn hwnd_to_raw(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

/// Reconstructs a Win32 [`HWND`] from its integer representation.
#[inline]
pub fn hwnd_from_raw(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// High-level events emitted by [`DragTracker`] to [`crate::mouse::controller::MouseController`].
///
/// Window handles are carried as `isize` (convertible via [`hwnd_from_raw`]) so
/// events are `Send` across `mpsc` channels in `windows` 0.58.
#[derive(Debug, Clone, Copy)]
pub enum DragEvent {
    /// User began an interactive move or resize loop on `hwnd`.
    DragStarted { hwnd: isize, initial_rect: Rect },
    /// Drag was classified as a resize (cancel preview and reset tracked snap state).
    ResizeDetected { hwnd: isize },
    /// Snapped or maximized window was restored to its `untiled_rect` during drag-out.
    Untiled { hwnd: isize, restored_rect: Rect },
    /// Active snap zone changed (or cleared when `hit` is `None`).
    ZoneChanged {
        hwnd: isize,
        hit: Option<ZoneHit>,
        monitor: Option<MonitorRect>,
    },
    /// Interactive drag finished (`MOVESIZEEND` or safety fallback).
    DragEnded {
        hwnd: isize,
        initial_rect: Rect,
        final_rect: Rect,
        /// Original floating `untiled_rect` if the window was untiled earlier in this drag.
        preserved_untiled_rect: Option<Rect>,
        active_hit: Option<ZoneHit>,
        monitor: Option<MonitorRect>,
        was_resize: bool,
        cancelled: bool,
    },
    /// A top-level window was destroyed (garbage-collect tracked state).
    WindowDestroyed { hwnd: isize },
}

/// Owned handle to the background WinEvent / optional mouse hook tracker thread.
///
/// Dropping `DragTracker` posts `WM_QUIT`, unhooks all Win32 hooks cleanly, and
/// joins its dedicated message-loop thread.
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
                run_tracker_thread(config, untiled_store, tx, ready_tx);
            })
            .map_err(|e| format!("failed to spawn mouse drag tracker thread: {e}"))?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| "mouse drag tracker thread exited before initialization".to_string())??;

        Ok(Self {
            thread_id,
            join: Some(join),
        })
    }

    /// Stops the drag tracker thread and unhooks all Win32 hooks.
    pub fn stop(&mut self) {
        if let Some(join) = self.join.take() {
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

#[derive(Debug, Clone, Copy)]
struct RawWinEvent {
    event: u32,
    hwnd: HWND,
}

thread_local! {
    /// Lock-free single-thread queue populated by `win_event_proc` so Win32
    /// callbacks never hold a `RefCell` borrow across re-entrant Win32 calls.
    static RAW_WIN_EVENTS: RefCell<VecDeque<RawWinEvent>> = const { RefCell::new(VecDeque::new()) };
    /// Thread ID targeted by `low_level_mouse_proc` when `enable_drag_from_maximize` is enabled.
    static MOUSE_HOOK_TARGET_TID: RefCell<u32> = const { RefCell::new(0) };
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
    if hwnd.0.is_null() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    let was_empty = RAW_WIN_EVENTS.with(|queue| {
        let mut q = queue.borrow_mut();
        let empty = q.is_empty();
        q.push_back(RawWinEvent { event, hwnd });
        empty
    });
    // `WINEVENT_OUTOFCONTEXT` callbacks are dispatched *inside* `GetMessageW`
    // without causing `GetMessageW` to return; post a coalesced wake message
    // whenever the queue transitions from empty -> non-empty.
    if was_empty {
        let tid = MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow());
        if tid != 0 {
            let _ = PostThreadMessageW(tid, WM_WINEVENT_WAKE, WPARAM(0), LPARAM(0));
        }
    }
}

#[inline]
pub(crate) fn pack_lparam(x: i32, y: i32) -> LPARAM {
    let lx = (x as i16 as u16) as usize;
    let ly = (y as i16 as u16) as usize;
    LPARAM(((ly << 16) | lx) as isize)
}

#[inline]
fn unpack_lparam(lp: LPARAM) -> (i32, i32) {
    let raw = lp.0 as usize;
    let x = (raw & 0xFFFF) as u16 as i16 as i32;
    let y = ((raw >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code < 0 || lparam.0 == 0 {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let msg = wparam.0 as u32;
    match msg {
        WM_LBUTTONDOWN => {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let tid = MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow());
            if tid != 0 {
                let _ = PostThreadMessageW(
                    tid,
                    WM_DRAG_MOUSE_DOWN,
                    WPARAM(0),
                    pack_lparam(info.pt.x, info.pt.y),
                );
            }
        }
        WM_MOUSEMOVE if WATCHING_MAX_DRAG.load(Ordering::Relaxed) => {
            // Fast path: 1 relaxed atomic load (~10 ns) when not dragging a maximized titlebar.
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let tid = MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow());
            if tid != 0 {
                let _ = PostThreadMessageW(
                    tid,
                    WM_DRAG_MOUSE_MOVE,
                    WPARAM(0),
                    pack_lparam(info.pt.x, info.pt.y),
                );
            }
        }
        WM_LBUTTONUP if WATCHING_MAX_DRAG.swap(false, Ordering::Relaxed) => {
            let tid = MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow());
            if tid != 0 {
                let _ = PostThreadMessageW(tid, WM_DRAG_MOUSE_UP, WPARAM(0), LPARAM(0));
            }
        }
        _ => {}
    }

    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

#[inline]
fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

#[inline]
fn is_key_down(vk: u16) -> bool {
    unsafe { (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0 }
}

/// Queries `WM_NCHITTEST` with a short timeout (`SMTO_ABORTIFHUNG`) so hung
/// windows can never stall our tracker thread.
fn nchittest_safe(hwnd: HWND, x: i32, y: i32) -> Option<isize> {
    let mut result: usize = 0;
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

/// Generates local-X probe positions inside `[margin .. width - margin]` ordered
/// outward from `start_x` so caption-landing searches shift the window by the
/// smallest horizontal delta needed to clear browser tabs or caption buttons.
pub(crate) fn candidate_caption_probe_offsets(
    width: i32,
    start_x: i32,
    margin: i32,
    step: i32,
) -> Vec<i32> {
    if width <= 0 {
        return Vec::new();
    }
    let min_x = margin.clamp(0, (width - 1).max(0));
    let max_x = (width - 1 - margin).clamp(min_x, (width - 1).max(0));
    let step = step.max(1);
    let center = start_x.clamp(min_x, max_x);

    let mut out = Vec::with_capacity(24);
    let mut k = 1i32;
    loop {
        let right = center.saturating_add(k.saturating_mul(step));
        let left = center.saturating_sub(k.saturating_mul(step));
        let in_r = right <= max_x;
        let in_l = left >= min_x;
        if !in_r && !in_l {
            break;
        }
        // Prefer scanning rightward first (where browser empty titlebar space sits
        // to the right of tabs), then leftward (e.g. if cursor landed on - [] X).
        if in_r {
            out.push(right);
        }
        if in_l {
            out.push(left);
        }
        k += 1;
        if out.len() >= 24 {
            break;
        }
    }
    out
}

/// After shrinking a snapped/maximized window back to its restored floating rect,
/// verify that `cursor` still lands on `HTCAPTION` (empty draggable titlebar).
///
/// In tabbed browsers (Chrome, Edge, Brave, Firefox) and Win11 tabbed apps,
/// proportional shrinking can place a tab (`HTCLIENT`) or caption button directly
/// under the cursor. When that happens, scan across the restored titlebar for the
/// nearest genuine `HTCAPTION` spot and shift the window so the cursor lands on
/// empty titlebar space instead of tearing off a tab.
fn adjust_restored_rect_for_caption(
    hwnd: HWND,
    actual: Rect,
    cursor: (i32, i32),
    dpi: u32,
) -> Rect {
    if actual.width <= 0 || actual.height <= 0 {
        return actual;
    }
    if nchittest_safe(hwnd, cursor.0, cursor.1) == Some(HTCAPTION as isize) {
        return actual;
    }

    let scale = |px: i32| (((px as i64 * dpi.max(96) as i64) + 48) / 96) as i32;
    let margin = scale(16).min((actual.width / 4).max(1));
    let step = (actual.width / 16).clamp(scale(24).max(12), scale(48).max(24));
    let start_local_x = cursor.0 - actual.x;
    let probes = candidate_caption_probe_offsets(actual.width, start_local_x, margin, step);

    // 1. First search horizontally at the current cursor row (zero vertical shift).
    let min_y = scale(8).max(2);
    let max_y = (actual.height / 4).max(min_y);
    let row_y = cursor.1.clamp(actual.y + min_y, actual.y + max_y);
    for &lx in &probes {
        let px = actual.x + lx;
        if nchittest_safe(hwnd, px, row_y) == Some(HTCAPTION as isize) {
            let shifted = Rect {
                x: actual.x + (cursor.0 - px),
                y: actual.y + (cursor.1 - row_y),
                width: actual.width,
                height: actual.height,
            };
            return set_window_visible_rect(hwnd, shifted).unwrap_or(shifted);
        }
    }

    // 2. Fallback when the tab bar is completely full of tabs: probe the thin
    //    caption strip along the top edge of a restored browser window (~6 logical px).
    let top_strip_y = actual.y + scale(6).max(2);
    if (top_strip_y - row_y).abs() >= 2 {
        let cx = actual.x + start_local_x.clamp(margin, (actual.width - 1 - margin).max(margin));
        for px in std::iter::once(cx).chain(probes.iter().map(|&lx| actual.x + lx)) {
            if nchittest_safe(hwnd, px, top_strip_y) == Some(HTCAPTION as isize) {
                let shifted = Rect {
                    x: actual.x + (cursor.0 - px),
                    y: actual.y + (cursor.1 - top_strip_y),
                    width: actual.width,
                    height: actual.height,
                };
                return set_window_visible_rect(hwnd, shifted).unwrap_or(shifted);
            }
        }
    }

    actual
}

/// Start Windows' native mouse caption move loop (`WM_SYSCOMMAND` with
/// `SC_MOVE | HTCAPTION`) directly, bypassing custom `WM_NCLBUTTONDOWN` tab-strip
/// handlers in Chromium/Electron/browsers.
fn post_native_caption_move(hwnd: HWND, cursor: (i32, i32)) {
    let sc_move_caption = (SC_MOVE | HTCAPTION) as usize;
    unsafe {
        let _ = PostMessageW(
            hwnd,
            WM_SYSCOMMAND,
            WPARAM(sc_move_caption),
            pack_lparam(cursor.0, cursor.1),
        );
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
    // Sensible 70% fallback if WINDOWPLACEMENT had degenerate bounds.
    let w = ((fallback_work_area.width as f64) * 0.7).round() as i32;
    let h = ((fallback_work_area.height as f64) * 0.7).round() as i32;
    Rect {
        x: fallback_work_area.x + (fallback_work_area.width - w) / 2,
        y: fallback_work_area.y + (fallback_work_area.height - h) / 2,
        width: w.max(200),
        height: h.max(150),
    }
}

/// Converts a virtual-screen rectangle into `WINDOWPLACEMENT::rcNormalPosition`
/// workspace coordinates (relative to primary monitor work-area origin).
fn screen_to_workspace_rect(screen: Rect) -> windows::Win32::Foundation::RECT {
    let (ox, oy) = primary_monitor()
        .map(|m| (m.work_area.x, m.work_area.y))
        .unwrap_or((0, 0));
    windows::Win32::Foundation::RECT {
        left: screen.x - ox,
        top: screen.y - oy,
        right: screen.x + screen.width - ox,
        bottom: screen.y + screen.height - oy,
    }
}

struct ActiveDrag {
    hwnd: HWND,
    initial_visible_rect: Rect,
    start_cursor: (i32, i32),
    grab_offset: (i32, i32),
    classifier: MoveResizeClassifier,
    resize_emitted: bool,
    /// Saved `untiled_rect` candidate to restore once drag distance exceeds threshold.
    untile_candidate: Option<Rect>,
    /// Original floating `untiled_rect` preserved across drag-out -> re-snap.
    preserved_untiled_rect: Option<Rect>,
    untiled_in_this_drag: bool,
    monitors: Vec<MonitorRect>,
    dwell: ZoneDwellTracker,
    last_emitted_hit: Option<ZoneHit>,
    cancelled: bool,
    /// `true` once `VK_LBUTTON` has been observed pressed during this drag (distinguishes
    /// mouse drags from keyboard `Alt+Space -> Move` sessions).
    used_lbutton: bool,
    button_released_at: Option<Instant>,
    location_hook: HWINEVENTHOOK,
    /// Deadline during which a synthetic `MOVESIZEEND` from untile re-anchoring
    /// should not terminate the active drag.
    reanchoring_until: Option<Instant>,
}

impl ActiveDrag {
    fn unhook_location(&mut self) {
        if !self.location_hook.is_invalid() && !self.location_hook.0.is_null() {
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
}

struct PendingHandoff {
    hwnd: HWND,
    untiled_rect: Rect,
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
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn start_poll_timer(&mut self) {
        if self.poll_timer_id == 0 {
            let id = unsafe { SetTimer(HWND::default(), 0, DRAG_POLL_MS, None) };
            self.poll_timer_id = id;
        }
    }

    fn stop_poll_timer(&mut self) {
        if self.poll_timer_id != 0 {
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

    fn on_move_size_start(&mut self, hwnd: HWND) {
        // If we just restarted the move loop to re-anchor a wide untiled window,
        // fold this MOVESIZESTART seamlessly into the active drag.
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
            // Different window started dragging: finalize the previous drag safely.
            let prev = active.hwnd;
            self.on_move_size_end(prev, true);
        }

        // Disarm any pending drag-from-maximize candidate since a real OS move started.
        self.clear_max_candidate();

        if !is_snappable(hwnd)
            || (!is_maximized(hwnd) && !is_resizable(hwnd))
            || is_foreground_elevated_inaccessible(hwnd)
        {
            return;
        }

        let Some(vis) = visible_rect(hwnd) else {
            return;
        };
        let raw = raw_rect(hwnd).unwrap_or(vis);
        let cursor = cursor_pos().unwrap_or((vis.x + vis.width / 2, vis.y + 12));
        let dpi = dpi_for_window(hwnd);
        let monitors = enumerate_monitors();
        let started_maximized = is_maximized(hwnd);

        // Check if this MOVESIZESTART immediately followed our drag-from-maximize restore.
        let mut preserved_untiled = None;
        let mut untiled_already = false;
        if let Some(handoff) = self.pending_handoff.take() {
            if handoff.hwnd == hwnd && Instant::now() <= handoff.expires_at {
                preserved_untiled = Some(handoff.untiled_rect);
                untiled_already = true;
            }
        }

        // If the drag began while maximized (e.g. under `--keep-win-arranging`
        // or a custom-titlebar app handling its own unmaximize), repair
        // `rcNormalPosition` to our saved floating rect before Windows restores
        // it, and preserve that floating rect in case the user drops into a zone.
        if started_maximized && preserved_untiled.is_none() {
            let work_area = crate::win32::dpi::monitor_for_window(hwnd)
                .map(|m| m.work_area)
                .unwrap_or(vis);
            let saved = if let Some(stored) = self.untiled_store.take(hwnd) {
                let _ = sync_maximized_normal_rect(hwnd, stored, work_area);
                stored
            } else {
                fallback_normal_rect(hwnd, work_area)
            };
            preserved_untiled = Some(saved);
            untiled_already = true;
        }

        // Check if this window is currently tracked as tiled/snapped for untile-on-drag-out.
        let untile_candidate = if untiled_already {
            None
        } else {
            self.untiled_store
                .get(hwnd)
                .filter(|saved| !same_size(vis, *saved, DEFAULT_TOLERANCE))
        };

        // Scope EVENT_OBJECT_LOCATIONCHANGE strictly to the dragged window's process & thread
        // so we incur zero global location-change traffic when idle or from other apps.
        let mut pid: u32 = 0;
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let location_hook = if pid != 0 {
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

        let grab_offset = (cursor.0 - vis.x, cursor.1 - vis.y);

        let used_lbutton = is_key_down(VK_LBUTTON.0) || untiled_already;

        self.active = Some(ActiveDrag {
            hwnd,
            initial_visible_rect: vis,
            start_cursor: cursor,
            grab_offset,
            classifier: MoveResizeClassifier::with_maximized(raw, dpi, started_maximized),
            resize_emitted: false,
            untile_candidate,
            preserved_untiled_rect: preserved_untiled,
            untiled_in_this_drag: untiled_already,
            monitors,
            dwell: ZoneDwellTracker::new(),
            last_emitted_hit: None,
            cancelled: false,
            used_lbutton,
            button_released_at: None,
            location_hook,
            reanchoring_until: None,
        });

        self.start_poll_timer();
        let _ = self.tx.send(DragEvent::DragStarted {
            hwnd: hwnd_to_raw(hwnd),
            initial_rect: vis,
        });
    }

    fn on_location_change(&mut self, hwnd: HWND) {
        let should_update = if let Some(active) = self.active.as_mut() {
            if active.hwnd != hwnd || !active.used_lbutton || active.button_released_at.is_some() {
                false
            } else {
                let reanchoring = active
                    .reanchoring_until
                    .is_some_and(|until| Instant::now() <= until);
                if !reanchoring && !is_key_down(VK_LBUTTON.0) {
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
            self.update_active_drag();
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

        // Escape cancels drag in Windows without snapping.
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

        // Safety net: for mouse drags, if the left button was released and
        // MOVESIZEEND has not arrived within RELEASE_GRACE_MS (and we are not
        // mid-reanchor), close out the drag. While waiting for MOVESIZEEND after
        // mouse-up, freeze dwell updates so top-half/shared-edge timers never
        // mature after the user already released the button.
        let button_down = is_key_down(VK_LBUTTON.0);
        let (should_force_end, freeze_updates) = if let Some(a) = self.active.as_mut() {
            if button_down {
                a.used_lbutton = true;
            }
            if !a.used_lbutton {
                // Keyboard move (`Alt+Space -> Move`): never auto-end on !VK_LBUTTON
                // and do not run mouse edge snapping.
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

        self.update_active_drag();
    }

    fn update_active_drag(&mut self) {
        let now_ms = self.now_ms();

        // Step 1: Observe window rect on BOTH location-change events and poll ticks
        // so a resize starting before the first LOCATIONCHANGE can never falsely
        // trigger untile-on-drag-out or snap zones while still Pending.
        let (hwnd, is_move, needs_untile) = {
            let Some(active) = self.active.as_mut() else {
                return;
            };
            if active.cancelled {
                return;
            }
            let hwnd = active.hwnd;

            if let Some(cur_raw) = raw_rect(hwnd) {
                let cur_dpi = dpi_for_window(hwnd);
                let cur_max = is_maximized(hwnd);
                let kind = active
                    .classifier
                    .observe_with_maximized(cur_raw, cur_dpi, cur_max);
                if kind == DragKind::Resize && !active.resize_emitted {
                    active.resize_emitted = true;
                    active.untile_candidate = None;
                    active.dwell.reset();
                    // User is manually resizing: drop any saved untiled_rect.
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

            // Strictly require confirmed Move (not Pending or Resize) before
            // triggering untile-on-drag-out or snap zones.
            if active.classifier.kind() != DragKind::Move {
                (hwnd, false, None)
            } else {
                let untile_info = if !active.untiled_in_this_drag {
                    if let (Some(saved), Some(cursor)) = (active.untile_candidate, cursor_pos()) {
                        let dpi = dpi_for_window(hwnd);
                        let scaled_thresh =
                            ((self.config.zones.drag_out_threshold_px as i64 * dpi.max(96) as i64
                                + 48)
                                / 96) as i32;
                        if exceeded_drag_threshold(active.start_cursor, cursor, scaled_thresh) {
                            Some((
                                saved,
                                cursor,
                                active.initial_visible_rect,
                                active.grab_offset,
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

        // Step 2: Execute untile-on-drag-out if threshold was crossed.
        if let Some((saved_untiled, cursor, initial_vis, grab_offset)) = needs_untile {
            self.perform_untile_on_drag_out(hwnd, saved_untiled, cursor, initial_vis, grab_offset);
        }

        // Step 3: Hit-test cursor against 9 snap zones (with shared-edge dwell).
        let Some(cursor) = cursor_pos() else {
            return;
        };
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.classifier.kind() != DragKind::Move || active.cancelled {
            return;
        }

        let raw_hit = hit_test_zone(&active.monitors, cursor.0, cursor.1, &self.config.zones);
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

    fn perform_untile_on_drag_out(
        &mut self,
        hwnd: HWND,
        saved_untiled: Rect,
        cursor: (i32, i32),
        initial_vis: Rect,
        grab_offset: (i32, i32),
    ) {
        let restored =
            restore_rect_under_cursor(cursor, initial_vis, saved_untiled, Some(grab_offset));

        // Consume saved rect from store, while preserving it on ActiveDrag in case
        // the user immediately drops the window into another snap zone.
        let _ = self.untiled_store.take(hwnd);

        let cur_vis = visible_rect(hwnd).unwrap_or(initial_vis);
        let cur_raw_before = raw_rect(hwnd);

        // Check whether the dragged point hits HTCAPTION so we can cleanly exit
        // Windows' stale SC_MOVE loop (user32!xxxMoveSize, which otherwise keeps
        // the pre-untile snapped width/height cached in MOVESIZEDATA and overwrites
        // our restored size on the next WM_MOUSEMOVE), apply `restored`, and
        // restart the caption drag loop with the restored dimensions.
        let is_caption = nchittest_safe(hwnd, cursor.0, cursor.1) == Some(HTCAPTION as isize)
            || nchittest_safe(hwnd, cur_vis.x + grab_offset.0, cur_vis.y + grab_offset.1)
                == Some(HTCAPTION as isize);

        // Update classifier BEFORE resizing so our own restore (and any in-flight
        // location-change still carrying the pre-untile snapped size) is never
        // mistaken for a manual resize.
        let insets_before = crate::win32::window::frame_insets(hwnd);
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

        if is_caption {
            // 1. Exit the stale SC_MOVE loop before resizing so MOVESIZEDATA is discarded.
            let mut ignored: usize = 0;
            unsafe {
                let _ = SendMessageTimeoutW(
                    hwnd,
                    WM_CANCELMODE,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_NORMAL,
                    NCHITTEST_TIMEOUT_MS,
                    Some(&mut ignored),
                );
            }
        }

        // 2. Apply the restored untiled rect proportionally anchored under the cursor,
        //    then ensure the cursor lands on genuine `HTCAPTION` (not a browser tab).
        let live_cursor = cursor_pos().unwrap_or(cursor);
        let mut actual = set_window_visible_rect(hwnd, restored).unwrap_or(restored);
        if is_caption {
            let dpi = dpi_for_window(hwnd);
            actual = adjust_restored_rect_for_caption(hwnd, actual, live_cursor, dpi);
        }
        if let Some(raw_after) = raw_rect(hwnd) {
            if let Some(active) = self.active.as_mut() {
                active.classifier.expect_size(raw_after.size());
            }
        }

        if is_caption && is_key_down(VK_LBUTTON.0) {
            // 3. Restart the OS move loop directly via WM_SYSCOMMAND(SC_MOVE | HTCAPTION)
            //    so tabbed browsers never intercept WM_NCLBUTTONDOWN as a tab-detach drag.
            let post_cursor = cursor_pos().unwrap_or(live_cursor);
            post_native_caption_move(hwnd, post_cursor);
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
        // Ignore the synthetic MOVESIZEEND caused by our proportional untile re-anchor.
        if !force_cancel {
            if let Some(until) = active.reanchoring_until {
                if Instant::now() <= until {
                    return;
                }
            }
        }

        let mut finished = match self.active.take() {
            Some(a) => a,
            None => return,
        };
        finished.unhook_location();
        self.stop_poll_timer();

        // Final observation at drag end so a quick flick or resize ending before
        // the last LOCATIONCHANGE is still classified accurately.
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

        let final_hit = if is_move && !cancelled && finished.used_lbutton {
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
                finished.last_emitted_hit.or_else(|| finished.dwell.active())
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
        if self.active.as_ref().is_some_and(|a| a.hwnd == hwnd) {
            self.on_move_size_end(hwnd, true);
        }
        if self
            .max_candidate
            .as_ref()
            .is_some_and(|c| c.hwnd == hwnd)
        {
            self.clear_max_candidate();
        }
        self.untiled_store.remove(hwnd);
        let _ = self.tx.send(DragEvent::WindowDestroyed {
            hwnd: hwnd_to_raw(hwnd),
        });
    }

    // --- Optional drag-from-maximize handling (off-hook, on tracker thread) ---

    fn clear_max_candidate(&mut self) {
        self.max_candidate = None;
        WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
    }

    fn on_mouse_down(&mut self, x: i32, y: i32) {
        self.clear_max_candidate();
        if !self.config.enable_drag_from_maximize || self.active.is_some() {
            return;
        }

        let raw_hwnd = unsafe { WindowFromPoint(POINT { x, y }) };
        if raw_hwnd.0.is_null() {
            return;
        }
        let hwnd = unsafe { GetAncestor(raw_hwnd, GA_ROOT) };
        if !is_maximized(hwnd)
            || !is_snappable(hwnd)
            || is_foreground_elevated_inaccessible(hwnd)
        {
            return;
        }

        let Some(max_rect) = visible_rect(hwnd) else {
            return;
        };
        let work_area = crate::win32::dpi::monitor_for_window(hwnd)
            .map(|m| m.work_area)
            .unwrap_or(max_rect);

        // If this maximized window was previously snapped (e.g. Top half -> Maximize
        // via Win+Up twice or clicking the native Maximize button), repair its
        // `rcNormalPosition` BEFORE checking `is_caption`. That way, clicking
        // Restore (`[]`), double-clicking the titlebar, OR dragging a custom
        // Electron/Chromium titlebar all unmaximize to the saved floating rect
        // instead of the stale snapped half.
        if let Some(saved_floating) = self.untiled_store.get(hwnd) {
            let _ = sync_maximized_normal_rect(hwnd, saved_floating, work_area);
        }

        // Only engage drag-from-maximize when the click actually hits the window's
        // titlebar caption. Also check `raw_hwnd` for WinUI 3 / XAML Island child
        // titlebars (e.g. Store Notepad, Windows 11 File Explorer) where the child
        // input bridge sits over the top bar.
        let is_caption = nchittest_safe(hwnd, x, y) == Some(HTCAPTION as isize)
            || (raw_hwnd != hwnd && nchittest_safe(raw_hwnd, x, y) == Some(HTCAPTION as isize));
        if !is_caption {
            return;
        }
        // Guard against a quick click where LBUTTON was already released before
        // WM_NCHITTEST returned.
        if !is_key_down(VK_LBUTTON.0) {
            return;
        }

        let dpi = dpi_for_window(hwnd);

        self.max_candidate = Some(MaxDragCandidate {
            hwnd,
            start_cursor: (x, y),
            maximized_rect: max_rect,
            work_area,
            dpi,
        });
        WATCHING_MAX_DRAG.store(true, Ordering::Relaxed);
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        let Some(cand) = self.max_candidate.as_ref() else {
            WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
            return;
        };

        if !is_key_down(VK_LBUTTON.0) || !is_valid_window(cand.hwnd) || !is_maximized(cand.hwnd) {
            self.clear_max_candidate();
            return;
        }

        let sys_drag = unsafe { GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG)) };
        let scaled_cfg = ((self.config.zones.drag_out_threshold_px as i64 * cand.dpi.max(96) as i64
            + 48)
            / 96) as i32;
        let threshold = sys_drag.max(scaled_cfg).max(4);

        if !exceeded_drag_threshold(cand.start_cursor, (x, y), threshold) {
            return;
        }

        let cand = match self.max_candidate.take() {
            Some(c) => c,
            None => return,
        };
        WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);

        let untiled_rect = self
            .untiled_store
            .take(cand.hwnd)
            .unwrap_or_else(|| fallback_normal_rect(cand.hwnd, cand.work_area));
        // Keep vertical grab offset comfortably inside the restored titlebar
        // (>= 14 logical px from top) so clicking near y=0 on a maximized window
        // never lands on the restored window's top resize border (HTTOP).
        let min_caption_y = (((14i64 * cand.dpi.max(96) as i64) + 48) / 96) as i32;
        let max_caption_y = (untiled_rect.height / 4).max(min_caption_y).max(1);
        let raw_grab_y = cand.start_cursor.1 - cand.maximized_rect.y;
        let grab_offset = (
            cand.start_cursor.0 - cand.maximized_rect.x,
            raw_grab_y.clamp(min_caption_y, max_caption_y),
        );
        let restored = restore_rect_under_cursor(
            (x, y),
            cand.maximized_rect,
            untiled_rect,
            Some(grab_offset),
        );

        // Cancel any leftover capture from the initial titlebar click, then
        // unmaximize cleanly without native DWM zoom flash directly under cursor.
        let mut ignored: usize = 0;
        unsafe {
            let _ = SendMessageTimeoutW(
                cand.hwnd,
                WM_CANCELMODE,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_NORMAL,
                NCHITTEST_TIMEOUT_MS,
                Some(&mut ignored),
            );
        }
        {
            let _guard = TransitionGuard::new(cand.hwnd);
            let mut wp = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if unsafe { GetWindowPlacement(cand.hwnd, &mut wp) }.is_ok() {
                let mut est_insets = frame_insets(cand.hwnd);
                est_insets.top = 0;
                let est_raw = compensate_for_insets(restored, est_insets);
                wp.rcNormalPosition = screen_to_workspace_rect(est_raw);
                wp.showCmd = SW_SHOWNORMAL.0 as u32;
                let _ = unsafe { SetWindowPlacement(cand.hwnd, &wp) };
            }
            if is_maximized(cand.hwnd) {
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

        // Hand off smoothly to Windows' native caption move loop via
        // WM_SYSCOMMAND(SC_MOVE | HTCAPTION) so tabbed browsers move the whole
        // window rather than detaching a tab under the cursor.
        if is_key_down(VK_LBUTTON.0) {
            let post_cursor = cursor_pos().unwrap_or(live_cursor);
            post_native_caption_move(cand.hwnd, post_cursor);
        }
    }

    fn on_mouse_up(&mut self) {
        self.clear_max_candidate();
    }

    fn shutdown(&mut self) {
        self.clear_max_candidate();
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
    ready_tx: mpsc::Sender<Result<u32, String>>,
) {
    let tid = unsafe { GetCurrentThreadId() };

    // Ensure message queue exists before signaling readiness.
    let mut dummy = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut dummy, HWND::default(), 0, 0, PM_NOREMOVE);
    }

    RAW_WIN_EVENTS.with(|q| q.borrow_mut().clear());
    MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow_mut() = tid);
    WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);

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
        let _ = ready_tx.send(Err(
            "SetWinEventHook(MOVESIZESTART..MOVESIZEEND) failed".to_string()
        ));
        return;
    }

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

    let mouse_ll_hook = if config.enable_drag_from_maximize {
        let hmodule = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), hmodule, 0) }.ok()
    } else {
        None
    };

    let _ = ready_tx.send(Ok(tid));

    let mut runtime = TrackerRuntime::new(config, untiled_store, tx);
    let mut msg = MSG::default();
    loop {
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
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }

        runtime.drain_win_events();
    }

    runtime.shutdown();
    WATCHING_MAX_DRAG.store(false, Ordering::Relaxed);
    MOUSE_HOOK_TARGET_TID.with(|t| *t.borrow_mut() = 0);
    RAW_WIN_EVENTS.with(|q| q.borrow_mut().clear());

    unsafe {
        if let Some(hhook) = mouse_ll_hook {
            let _ = UnhookWindowsHookEx(hhook);
        }
        if !hook_destroy.is_invalid() && !hook_destroy.0.is_null() {
            let _ = UnhookWinEvent(hook_destroy);
        }
        let _ = UnhookWinEvent(hook_movesize);
    }
}

/// Pure WYSIWYG release resolver for mouse snapping:
/// - If the cursor is on a shared inter-monitor edge and no preview was shown
///   (`last_emitted_hit.is_none()`), refuses to activate an unpreviewed shared-edge snap.
/// - Otherwise evaluates outer-edge flicks cleanly against `dwell`.
fn resolve_release_hit(
    raw: Option<ZoneHit>,
    last_emitted_hit: Option<ZoneHit>,
    dwell: &mut ZoneDwellTracker,
    now_ms: u64,
    cfg: &ZoneConfig,
) -> Option<ZoneHit> {
    match (raw, last_emitted_hit) {
        (Some(r), None) if r.is_shared_edge => None,
        _ => dwell.update(raw, now_ms, cfg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_caption_probe_offsets_search_outward_within_bounds() {
        let probes = candidate_caption_probe_offsets(1150, 575, 16, 40);
        assert!(!probes.is_empty());
        // First pair expands symmetrically outward from 575, preferring right first.
        assert_eq!(probes[0], 615);
        assert_eq!(probes[1], 535);
        assert_eq!(probes[2], 655);
        assert_eq!(probes[3], 495);
        assert!(probes.iter().all(|&x| (16..=(1150 - 17)).contains(&x)));

        // Near right edge (e.g. cursor landed on - [] X buttons): scans leftward cleanly.
        let right_probes = candidate_caption_probe_offsets(1000, 970, 16, 40);
        assert!(!right_probes.is_empty());
        assert!(right_probes[0] < 970);
        assert!(right_probes.iter().all(|&x| (16..=(1000 - 17)).contains(&x)));
    }

    #[test]
    fn classifier_detects_pure_move_even_with_small_jitter() {
        let start = Rect::new(100, 100, 800, 600);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(clf.kind(), DragKind::Pending);

        // Electron/Chromium custom titlebars can jitter by 1-2 px during drags.
        assert_eq!(clf.observe(Rect::new(150, 110, 801, 599), 96), DragKind::Move);
        assert_eq!(clf.observe(Rect::new(260, 140, 800, 600), 96), DragKind::Move);
    }

    #[test]
    fn classifier_detects_resize_from_any_edge() {
        let start = Rect::new(100, 100, 800, 600);

        // Right/bottom edge resize (origin unchanged, size changes).
        let mut clf_rb = MoveResizeClassifier::new(start, 96);
        assert_eq!(
            clf_rb.observe(Rect::new(100, 100, 840, 600), 96),
            DragKind::Resize
        );

        // Left/top edge resize (both origin and size change).
        let mut clf_lt = MoveResizeClassifier::new(start, 96);
        assert_eq!(
            clf_lt.observe(Rect::new(80, 90, 820, 610), 96),
            DragKind::Resize
        );
        // Once classified as resize, remains resize even if moved later.
        assert_eq!(
            clf_lt.observe(Rect::new(85, 95, 820, 610), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_stays_pending_until_window_actually_moves_or_resizes() {
        let start = Rect::new(0, 0, 960, 1040);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(clf.kind(), DragKind::Pending);

        // Observing unchanged rect (e.g., poll tick before drag moves) remains Pending,
        // preventing premature untile-on-drag-out or snap-zone activation.
        assert_eq!(clf.observe(start, 96), DragKind::Pending);
        assert_ne!(clf.kind(), DragKind::Move);

        // First real resize goes straight Pending -> Resize without ever becoming Move.
        assert_eq!(
            clf.observe(Rect::new(0, 0, 980, 1040), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_does_not_misclassify_cross_dpi_move_as_resize() {
        let start = Rect::new(100, 100, 800, 600);
        let mut clf = MoveResizeClassifier::new(start, 96);
        assert_eq!(clf.observe(Rect::new(1800, 100, 800, 600), 96), DragKind::Move);

        // Crossing onto a 150% DPI monitor rescales window to 1200x900 via WM_DPICHANGED.
        assert_eq!(
            clf.observe(Rect::new(1950, 100, 1200, 900), 144),
            DragKind::Move
        );
        // Continuing move at new DPI stays Move.
        assert_eq!(
            clf.observe(Rect::new(2100, 120, 1200, 900), 144),
            DragKind::Move
        );
    }

    #[test]
    fn classifier_allows_programmatic_untile_resize_during_move() {
        let snapped = Rect::new(0, 0, 960, 1040);
        let mut clf = MoveResizeClassifier::new(snapped, 96);
        assert_eq!(clf.observe(Rect::new(10, 5, 960, 1040), 96), DragKind::Move);

        // Untile-on-drag-out resizes window to saved 800x600 floating size while
        // tolerating any in-flight snapback frame from the previous SC_MOVE loop.
        clf.allow_snapback_size(snapped.size());
        clf.expect_size(Size::new(800, 600));
        assert_eq!(clf.observe(Rect::new(40, 20, 800, 600), 96), DragKind::Move);
        assert_eq!(
            clf.observe(Rect::new(55, 25, 960, 1040), 96),
            DragKind::Move
        );
        // Any unrelated size change is still classified as Resize.
        assert_eq!(
            clf.observe(Rect::new(55, 25, 700, 500), 96),
            DragKind::Resize
        );
    }

    #[test]
    fn classifier_tolerates_native_unmaximize_on_drag_from_maximized() {
        let maximized = Rect::new(0, 0, 1920, 1034);
        let mut clf = MoveResizeClassifier::with_maximized(maximized, 96, true);
        assert_eq!(clf.kind(), DragKind::Pending);

        // Windows natively unmaximizes Notepad 29ms into the drag (1920x1034 -> 758x514).
        assert_eq!(
            clf.observe_with_maximized(Rect::new(340, 22, 758, 514), 96, false),
            DragKind::Move
        );
        // Continuing the move drag at the restored size stays Move.
        assert_eq!(
            clf.observe_with_maximized(Rect::new(1200, 140, 758, 514), 96, false),
            DragKind::Move
        );
        // An in-flight stale maximized frame is still tolerated as Move.
        assert_eq!(
            clf.observe_with_maximized(Rect::new(0, 0, 1920, 1034), 96, false),
            DragKind::Move
        );
        // An unrelated manual size change afterward still classifies as Resize.
        assert_eq!(
            clf.observe_with_maximized(Rect::new(1200, 140, 620, 480), 96, false),
            DragKind::Resize
        );
    }

    #[test]
    fn pack_and_unpack_lparam_preserves_negative_monitor_coords() {
        let lp = pack_lparam(-1280, -340);
        assert_eq!(unpack_lparam(lp), (-1280, -340));

        let lp2 = pack_lparam(3839, 2159);
        assert_eq!(unpack_lparam(lp2), (3839, 2159));
    }

    #[test]
    fn untiled_store_preserves_original_rect_on_record_if_absent() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x1234 as *mut c_void);
        let floating = Rect::new(200, 150, 800, 600);
        let half = Rect::new(0, 0, 960, 1040);

        store.record_if_absent(hwnd, floating);
        store.record_if_absent(hwnd, half);
        assert_eq!(store.get(hwnd), Some(floating));

        assert_eq!(store.take(hwnd), Some(floating));
        assert_eq!(store.get(hwnd), None);
    }

    #[test]
    fn resolve_release_hit_respects_unpreviewed_shared_edge_and_outer_top_zones() {
        use crate::core::mouse_zones::SnapZone;

        let cfg = ZoneConfig::default();
        let left_mon = MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1040),
            scale_dpi: 96,
            primary: true,
        };
        let right_mon = MonitorRect {
            id: 2,
            bounds: Rect::new(1920, 0, 1920, 1080),
            work_area: Rect::new(1920, 0, 1920, 1040),
            scale_dpi: 96,
            primary: false,
        };

        // Top center third -> Full immediately (no timer); flanking top bands -> Top half immediately.
        let mut dwell = ZoneDwellTracker::new();
        let raw_full = hit_test_zone(&[left_mon], 960, 2, &cfg);
        assert_eq!(
            resolve_release_hit(raw_full, raw_full, &mut dwell, 50, &cfg).map(|h| h.zone),
            Some(SnapZone::Full)
        );
        let raw_top_left_band = hit_test_zone(&[left_mon], 300, 2, &cfg);
        assert_eq!(
            resolve_release_hit(raw_top_left_band, raw_top_left_band, &mut dwell, 50, &cfg)
                .map(|h| h.zone),
            Some(SnapZone::Top)
        );

        // Unpreviewed shared-edge release must NOT snap if last_emitted_hit was None.
        let raw_shared = hit_test_zone(&[left_mon, right_mon], 1919, 500, &cfg);
        assert!(raw_shared.is_some_and(|h| h.is_shared_edge));
        let mut dwell2 = ZoneDwellTracker::new();
        let _ = dwell2.update(raw_shared, 0, &cfg);
        assert_eq!(resolve_release_hit(raw_shared, None, &mut dwell2, 300, &cfg), None);
    }
}
