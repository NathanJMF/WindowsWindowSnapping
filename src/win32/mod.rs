//! Update-safe Win32/DWM platform layer.
//!
//! Uses only documented Win32, DWM, HiDPI, Registry, and Security APIs —
//! no undocumented DWM internals, no Explorer patching, and no DLL injection.

pub mod dpi;
pub mod elevation;
pub mod keyboard;
pub mod settings;
pub mod window;

pub use dpi::{
    dpi_for_monitor, dpi_for_window, enable_per_monitor_dpi_v2, enumerate_monitors,
    monitor_for_point, monitor_for_window, monitor_index_for_point, monitor_index_for_window,
    monitor_info_from_handle, primary_monitor, rect_from_win32, rect_to_win32,
    virtual_screen_rect, DEFAULT_DPI,
};
pub use elevation::{
    install_logon_task, is_admin_protected_install_path, is_admin_write_protected_path,
    is_elevated, is_logon_task_installed, uninstall_logon_task, LOGON_TASK_NAME,
};
pub use keyboard::{KeyboardHook, SnapCommand};
pub use settings::{
    default_backup_path, has_saved_backup, read_current_snap_settings, restore_saved_settings,
    ElevatedSnapPassthrough, PassthroughFlags, SavedRegSz, SavedSettings, SettingsGuard,
    SnapSettingsSnapshot, DEFAULT_FULL_DISABLE_SNAP, EXPLORER_ADVANCED_DWORD_VALUES,
};
pub use window::{
    compensate_for_insets, compute_insets, flush_border_adjusted_rect, foreground_window,
    frame_insets, is_cloaked, is_foreground_elevated_inaccessible, is_maximized, is_minimized,
    is_resizable, is_snappable, is_valid_window, is_window_responsive, normal_rect, place_window,
    place_window_with_monitors, place_window_with_restore, raw_rect,
    resolve_maximized_normal_rect, restore_all_window_corners, restore_window_corners,
    set_snapped_corners, set_window_visible_rect, sync_maximized_normal_rect,
    visible_frame_border_thickness, visible_rect, window_class_name, window_title, FrameInsets,
    PlacementResult, TransitionGuard, MAX_VISIBLE_BORDER_COMPENSATION_PX,
};
