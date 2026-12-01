//! Custom Ubuntu-style mouse window snapping subsystem.
//!
//! Uses documented Win32/GDI/DWM APIs:
//! - [`drag_tracker`]: `SetWinEventHook` interactive drag tracking, DPI-aware
//!   move-vs-resize classification, perimeter hit-testing (top middle third=Full,
//!   flanking top bands=Top half, left/right/bottom=halves, 4 corners=quarters)
//!   with shared-edge dwell, untile-on-drag-out, and optional `WH_MOUSE_LL`
//!   drag-from-maximize.
//! - [`preview`]: Translucent, click-through (`WS_EX_LAYERED | WS_EX_TRANSPARENT |
//!   WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`) rounded-rectangle snap preview overlay
//!   positioned directly beneath the dragged window with smooth rect/opacity
//!   transitions.
//! - [`controller`]: Connects [`DragTracker`], [`PreviewOverlay`], per-window
//!   `untiled_rect` tracking, and snap/reset callbacks so mouse snaps trigger
//!   placement + reveal animation and reset the window's keyboard snap sequence
//!   per `RULES.md`.

pub mod controller;
mod drag_state;
pub mod drag_tracker;
pub mod preview;

pub use controller::{
    place_mouse_snap, MouseConfig, MouseController, MouseEvent, MouseSnapHandler, MouseSnapRequest,
};
pub use drag_tracker::{
    hwnd_from_raw, hwnd_to_raw, DragEvent, DragKind, DragTracker, DragTrackerConfig,
    MoveResizeClassifier, UntiledStore,
};
pub use preview::{
    inset_rect, premultiply_bgra, query_system_accent_rgb, render_rounded_rect_bgra,
    PreviewAnimator, PreviewFrame, PreviewOverlay, PreviewRenderParams, PreviewStyle,
};
