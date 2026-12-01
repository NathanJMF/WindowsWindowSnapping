//! High-level mouse snapping controller wiring [`DragTracker`],
//! [`PreviewOverlay`], per-window `untiled_rect` tracking, and snap/reset
//! callbacks.
//!
//! Per `RULES.md`:
//! - Manual mouse movement, resizing, or mouse snapping resets that window's
//!   keyboard snap sequence so the next `Win+Arrow` starts a fresh sequence.
//! - Dropping a dragged window inside any active perimeter zone (Full on quick
//!   top-edge drop, Top half on top-edge hover, Left/Right/Bottom halves, or any
//!   of the 4 corners) saves its pre-snap `untiled_rect` and invokes the
//!   placement/animation callback.

use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

use serde_json::json;
use windows::Win32::Foundation::HWND;

use crate::core::engine::Layout;
use crate::core::geometry::Rect;
use crate::core::monitor::MonitorRect;
use crate::core::mouse_zones::{SnapZone, ZoneConfig, ZoneHit};
use crate::core::trace::Tracer;
use crate::mouse::drag_tracker::{
    hwnd_from_raw, DragEvent, DragTracker, DragTrackerConfig, UntiledStore,
};
use crate::mouse::preview::{PreviewOverlay, PreviewStyle};
use crate::win32::dpi::{dpi_for_window, enumerate_monitors};
use crate::win32::window::{place_window_with_restore, PlacementResult};

/// Combined configuration for [`MouseController`].
#[derive(Debug, Clone)]
pub struct MouseConfig {
    pub zones: ZoneConfig,
    /// Enable custom `WH_MOUSE_LL` + `WM_NCHITTEST(HTCAPTION)` drag-from-maximize
    /// when `full_disable_snap` (`WindowArrangementActive=0`, the default) is active.
    pub enable_drag_from_maximize: bool,
    pub preview_style: PreviewStyle,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            zones: ZoneConfig::default(),
            enable_drag_from_maximize: true,
            preview_style: PreviewStyle::default(),
        }
    }
}

/// Request emitted when the user drops a dragged window inside an active snap zone.
///
/// `hwnd` is stored as `isize` so this struct is `Send + Sync` across channels;
/// call [`MouseSnapRequest::as_hwnd`] to obtain a Win32 [`HWND`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseSnapRequest {
    pub hwnd: isize,
    pub zone: SnapZone,
    pub layout: Layout,
    pub monitor: MonitorRect,
    pub monitor_idx: usize,
    pub target_rect: Rect,
    /// `true` for `SnapZone::Full` (top-edge maximize within monitor work area).
    pub maximize: bool,
    /// Window's visible frame at the moment the drag was released.
    pub from_rect: Rect,
    /// Saved floating `untiled_rect` to restore on future drag-out untiling.
    pub untiled_rect: Rect,
}

impl MouseSnapRequest {
    /// Returns the Win32 [`HWND`] for this snap request.
    #[inline]
    pub fn as_hwnd(&self) -> HWND {
        hwnd_from_raw(self.hwnd)
    }
}

/// Event stream emitted by [`MouseController::start_channel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    /// Manual move/resize drag began — cancel running snap animations and reset
    /// `hwnd`'s keyboard snap sequence per `RULES.md`.
    DragStarted { hwnd: isize },
    /// Drag was classified as a manual resize — reset `hwnd`'s keyboard sequence.
    Resized { hwnd: isize },
    /// Snapped or maximized window was restored to `restored_rect` during drag-out.
    Untiled { hwnd: isize, restored_rect: Rect },
    /// User dropped `hwnd` inside an active snap zone — perform placement +
    /// reveal animation and reset `hwnd`'s keyboard snap sequence per `RULES.md`.
    Snap(MouseSnapRequest),
    /// Top-level window was destroyed — prune any per-window keyboard state.
    WindowDestroyed { hwnd: isize },
}

impl MouseEvent {
    /// Returns the Win32 [`HWND`] targeted by this event.
    #[inline]
    pub fn as_hwnd(&self) -> HWND {
        match *self {
            MouseEvent::DragStarted { hwnd }
            | MouseEvent::Resized { hwnd }
            | MouseEvent::Untiled { hwnd, .. }
            | MouseEvent::WindowDestroyed { hwnd } => hwnd_from_raw(hwnd),
            MouseEvent::Snap(req) => req.as_hwnd(),
        }
    }
}

/// Callback trait for integrating [`MouseController`] with the application's
/// window placement, reveal animator, and keyboard snap state map.
pub trait MouseSnapHandler: Send + 'static {
    /// Called when the user drops a window in a snap zone.
    ///
    /// Implementations should place/animate the window to `request.target_rect`
    /// (maximizing when `request.maximize` is `true`) and reset `request.hwnd`'s
    /// keyboard snap sequence per `RULES.md`.
    fn on_snap(&mut self, request: MouseSnapRequest);

    /// Called when any interactive drag starts (move or resize).
    fn on_drag_started(&mut self, _hwnd: HWND) {}

    /// Called when a drag is classified as a manual resize.
    fn on_resized(&mut self, _hwnd: HWND) {}

    /// Called when a tiled or maximized window is restored during drag-out.
    fn on_untiled(&mut self, _hwnd: HWND, _restored_rect: Rect) {}

    /// Called when a top-level window is destroyed.
    fn on_window_destroyed(&mut self, _hwnd: HWND) {}
}

struct ChannelHandler {
    tx: mpsc::Sender<MouseEvent>,
}

impl MouseSnapHandler for ChannelHandler {
    fn on_snap(&mut self, request: MouseSnapRequest) {
        let _ = self.tx.send(MouseEvent::Snap(request));
    }

    fn on_drag_started(&mut self, hwnd: HWND) {
        let _ = self.tx.send(MouseEvent::DragStarted {
            hwnd: hwnd.0 as isize,
        });
    }

    fn on_resized(&mut self, hwnd: HWND) {
        let _ = self.tx.send(MouseEvent::Resized {
            hwnd: hwnd.0 as isize,
        });
    }

    fn on_untiled(&mut self, hwnd: HWND, restored_rect: Rect) {
        let _ = self.tx.send(MouseEvent::Untiled {
            hwnd: hwnd.0 as isize,
            restored_rect,
        });
    }

    fn on_window_destroyed(&mut self, hwnd: HWND) {
        let _ = self.tx.send(MouseEvent::WindowDestroyed {
            hwnd: hwnd.0 as isize,
        });
    }
}

/// Pure decision helper converting a completed drag into an optional
/// [`MouseSnapRequest`] and updating `untiled_store`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_drag_end(
    hwnd: HWND,
    initial_rect: Rect,
    final_rect: Rect,
    preserved_untiled_rect: Option<Rect>,
    active_hit: Option<ZoneHit>,
    monitor: Option<MonitorRect>,
    was_resize: bool,
    cancelled: bool,
    untiled_store: &UntiledStore,
) -> Option<MouseSnapRequest> {
    if was_resize {
        untiled_store.remove(hwnd);
        return None;
    }
    if cancelled {
        return None;
    }
    let (Some(hit), Some(mon)) = (active_hit, monitor) else {
        return None;
    };

    let untiled_rect = preserved_untiled_rect
        .or_else(|| untiled_store.get(hwnd))
        .unwrap_or(initial_rect);
    untiled_store.record(hwnd, untiled_rect);

    Some(MouseSnapRequest {
        hwnd: hwnd.0 as isize,
        zone: hit.zone,
        layout: hit.zone.to_layout(),
        monitor: mon,
        monitor_idx: hit.monitor_idx,
        target_rect: hit.target_rect,
        maximize: hit.zone == SnapZone::Full,
        from_rect: final_rect,
        untiled_rect,
    })
}

/// Convenience helper performing direct Win32 placement for a [`MouseSnapRequest`]
/// (usable standalone or as the placement commit callback inside `animator::reveal`).
pub fn place_mouse_snap(request: &MouseSnapRequest) -> Result<PlacementResult, String> {
    let monitors = enumerate_monitors();
    place_window_with_restore(
        request.as_hwnd(),
        request.target_rect,
        request.monitor.work_area,
        &monitors,
        request.maximize,
        request.maximize.then_some(request.untiled_rect),
    )
}

/// Running mouse snapping subsystem combining drag tracking, animated snap-zone
/// preview overlay, and per-window `untiled_rect` state.
///
/// Dropping `MouseController` stops all hooks, hides and destroys the preview
/// overlay, and joins its background threads cleanly.
pub struct MouseController {
    untiled_store: Arc<UntiledStore>,
    tracker: Option<DragTracker>,
    dispatch_join: Option<JoinHandle<()>>,
}

impl MouseController {
    /// Starts the mouse snapping subsystem and returns a [`MouseEvent`] receiver
    /// for integration into the main event loop.
    pub fn start_channel(
        config: MouseConfig,
        tracer: Arc<Tracer>,
    ) -> Result<(Self, mpsc::Receiver<MouseEvent>), String> {
        let (event_tx, event_rx) = mpsc::channel::<MouseEvent>();
        let ctrl = Self::start_with_handler(config, tracer, ChannelHandler { tx: event_tx })?;
        Ok((ctrl, event_rx))
    }

    /// Starts the mouse snapping subsystem using a custom [`MouseSnapHandler`].
    pub fn start_with_handler<H: MouseSnapHandler>(
        config: MouseConfig,
        tracer: Arc<Tracer>,
        handler: H,
    ) -> Result<Self, String> {
        let untiled_store = Arc::new(UntiledStore::new());
        let preview = PreviewOverlay::new_with_tracer(config.preview_style, Arc::clone(&tracer))?;
        let (drag_tx, drag_rx) = mpsc::channel::<DragEvent>();

        let tracker_cfg = DragTrackerConfig {
            zones: config.zones,
            enable_drag_from_maximize: config.enable_drag_from_maximize,
        };
        let tracker = DragTracker::start(tracker_cfg, Arc::clone(&untiled_store), drag_tx)?;

        let store_for_loop = Arc::clone(&untiled_store);
        let dispatch_join = thread::Builder::new()
            .name("wws-mouse-ctrl".to_string())
            .spawn(move || {
                run_controller_loop(drag_rx, preview, store_for_loop, tracer, handler);
            })
            .map_err(|e| format!("failed to spawn mouse controller thread: {e}"))?;

        Ok(Self {
            untiled_store,
            tracker: Some(tracker),
            dispatch_join: Some(dispatch_join),
        })
    }

    /// Records a window's pre-snap floating `untiled_rect` (only if not already
    /// tracked) so keyboard-snapped windows also untile smoothly when dragged out
    /// with the mouse.
    pub fn record_tiled(&self, hwnd: HWND, untiled_rect: Rect) {
        self.untiled_store.record_if_absent(hwnd, untiled_rect);
    }

    /// Clears any saved `untiled_rect` for `hwnd`.
    pub fn clear_tiled(&self, hwnd: HWND) {
        self.untiled_store.remove(hwnd);
    }

    /// Returns the currently saved `untiled_rect` for `hwnd`, if any.
    pub fn untiled_rect(&self, hwnd: HWND) -> Option<Rect> {
        self.untiled_store.get(hwnd)
    }

    /// Cleanly stops the drag tracker, hides/destroys the preview overlay, and
    /// joins background threads.
    pub fn stop(&mut self) {
        // Stopping tracker closes `drag_tx`, causing the dispatch loop to exit
        // and drop `PreviewOverlay`.
        if let Some(mut tracker) = self.tracker.take() {
            tracker.stop();
        }
        if let Some(join) = self.dispatch_join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for MouseController {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_controller_loop<H: MouseSnapHandler>(
    drag_rx: mpsc::Receiver<DragEvent>,
    preview: PreviewOverlay,
    untiled_store: Arc<UntiledStore>,
    tracer: Arc<Tracer>,
    mut handler: H,
) {
    while let Ok(event) = drag_rx.recv() {
        match event {
            DragEvent::DragStarted { hwnd, initial_rect } => {
                if tracer.is_enabled() {
                    tracer.trace(
                        "mouse-drag-start",
                        json!({
                            "hwnd": hwnd,
                            "rect": initial_rect,
                        }),
                    );
                }
                handler.on_drag_started(hwnd_from_raw(hwnd));
            }
            DragEvent::ResizeDetected { hwnd } => {
                preview.hide_immediate();
                if tracer.is_enabled() {
                    tracer.trace("mouse-drag-resize", json!({ "hwnd": hwnd }));
                }
                handler.on_resized(hwnd_from_raw(hwnd));
            }
            DragEvent::Untiled {
                hwnd,
                restored_rect,
            } => {
                if tracer.is_enabled() {
                    tracer.trace(
                        "mouse-untile",
                        json!({
                            "hwnd": hwnd,
                            "restored": restored_rect,
                        }),
                    );
                }
                handler.on_untiled(hwnd_from_raw(hwnd), restored_rect);
            }
            DragEvent::ZoneChanged { hwnd, hit, monitor } => {
                let win = hwnd_from_raw(hwnd);
                match hit {
                    Some(zone_hit) => {
                        let dpi = monitor
                            .map(|m| m.scale_dpi)
                            .unwrap_or_else(|| dpi_for_window(win));
                        preview.show_zone(zone_hit.target_rect, win, dpi);
                        if tracer.is_enabled() {
                            tracer.trace(
                                "mouse-zone-enter",
                                json!({
                                    "hwnd": hwnd,
                                    "zone": zone_hit.zone,
                                    "monitor": zone_hit.monitor_idx,
                                    "shared": zone_hit.is_shared_edge,
                                    "target": zone_hit.target_rect,
                                }),
                            );
                        }
                    }
                    None => {
                        preview.fade_out();
                        if tracer.is_enabled() {
                            tracer.trace("mouse-zone-leave", json!({ "hwnd": hwnd }));
                        }
                    }
                }
            }
            DragEvent::DragEnded {
                hwnd,
                initial_rect,
                final_rect,
                preserved_untiled_rect,
                active_hit,
                monitor,
                was_resize,
                cancelled,
            } => {
                // Always hide preview immediately on release so it never lingers
                // during placement or reveal animation.
                preview.hide_immediate();

                let win = hwnd_from_raw(hwnd);
                if let Some(req) = resolve_drag_end(
                    win,
                    initial_rect,
                    final_rect,
                    preserved_untiled_rect,
                    active_hit,
                    monitor,
                    was_resize,
                    cancelled,
                    &untiled_store,
                ) {
                    if tracer.is_enabled() {
                        tracer.trace(
                            "mouse-snap-commit",
                            json!({
                                "hwnd": req.hwnd,
                                "zone": req.zone,
                                "maximize": req.maximize,
                                "monitor": req.monitor_idx,
                                "from": req.from_rect,
                                "target": req.target_rect,
                                "untiled": req.untiled_rect,
                            }),
                        );
                    }
                    handler.on_snap(req);
                } else if tracer.is_enabled() {
                    tracer.trace(
                        "mouse-drag-end",
                        json!({
                            "hwnd": hwnd,
                            "was_resize": was_resize,
                            "cancelled": cancelled,
                        }),
                    );
                }
            }
            DragEvent::WindowDestroyed { hwnd } => {
                let win = hwnd_from_raw(hwnd);
                untiled_store.remove(win);
                handler.on_window_destroyed(win);
            }
        }
    }

    preview.hide_immediate();
    drop(preview);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    fn sample_monitor() -> MonitorRect {
        MonitorRect {
            id: 1,
            bounds: Rect::new(0, 0, 1920, 1080),
            work_area: Rect::new(0, 0, 1920, 1040),
            scale_dpi: 96,
            primary: true,
        }
    }

    #[test]
    fn resolve_drag_end_saves_untiled_rect_and_emits_snap_request() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x42 as *mut c_void);
        let mon = sample_monitor();
        let floating = Rect::new(300, 200, 800, 600);
        let bottom_rect = SnapZone::Bottom.target_rect(mon.work_area);
        let hit = ZoneHit {
            monitor_idx: 0,
            zone: SnapZone::Bottom,
            target_rect: bottom_rect,
            is_shared_edge: false,
        };

        let req = resolve_drag_end(
            hwnd,
            floating,
            Rect::new(400, 500, 800, 600),
            None,
            Some(hit),
            Some(mon),
            false,
            false,
            &store,
        )
        .expect("expected snap request");

        assert_eq!(req.zone, SnapZone::Bottom);
        assert_eq!(req.target_rect, bottom_rect);
        assert!(!req.maximize);
        assert_eq!(req.untiled_rect, floating);
        assert_eq!(store.get(hwnd), Some(floating));
    }

    #[test]
    fn resolve_drag_end_preserves_original_untiled_rect_across_resnap() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x43 as *mut c_void);
        let mon = sample_monitor();
        let original_floating = Rect::new(250, 150, 760, 540);
        let left_half = SnapZone::Left.target_rect(mon.work_area);
        let full_rect = SnapZone::Full.target_rect(mon.work_area);
        let hit = ZoneHit {
            monitor_idx: 0,
            zone: SnapZone::Full,
            target_rect: full_rect,
            is_shared_edge: false,
        };

        // Window started drag from left_half, untiled during drag (preserving original_floating),
        // then dropped into top edge (Full).
        let req = resolve_drag_end(
            hwnd,
            left_half,
            Rect::new(500, 10, 760, 540),
            Some(original_floating),
            Some(hit),
            Some(mon),
            false,
            false,
            &store,
        )
        .expect("expected full snap request");

        assert!(req.maximize);
        assert_eq!(req.untiled_rect, original_floating);
        assert_eq!(store.get(hwnd), Some(original_floating));
    }

    #[test]
    fn resolve_drag_end_clears_untiled_store_on_resize_and_skips_snap() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x44 as *mut c_void);
        let mon = sample_monitor();
        store.record(hwnd, Rect::new(100, 100, 800, 600));

        let hit = ZoneHit {
            monitor_idx: 0,
            zone: SnapZone::Right,
            target_rect: SnapZone::Right.target_rect(mon.work_area),
            is_shared_edge: false,
        };

        let req = resolve_drag_end(
            hwnd,
            Rect::new(0, 0, 960, 1040),
            Rect::new(0, 0, 1100, 1040),
            None,
            Some(hit),
            Some(mon),
            true,
            false,
            &store,
        );

        assert!(req.is_none());
        assert_eq!(store.get(hwnd), None);
    }

    #[test]
    fn resolve_drag_end_skips_snap_when_cancelled() {
        let store = UntiledStore::new();
        let hwnd = HWND(0x45 as *mut c_void);
        let mon = sample_monitor();
        let hit = ZoneHit {
            monitor_idx: 0,
            zone: SnapZone::TopLeft,
            target_rect: SnapZone::TopLeft.target_rect(mon.work_area),
            is_shared_edge: false,
        };

        let req = resolve_drag_end(
            hwnd,
            Rect::new(100, 100, 800, 600),
            Rect::new(10, 10, 800, 600),
            None,
            Some(hit),
            Some(mon),
            false,
            true,
            &store,
        );
        assert!(req.is_none());
    }
}
