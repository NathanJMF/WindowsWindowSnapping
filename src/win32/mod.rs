//! Update-safe Win32/DWM platform layer.
//!
//! Uses only documented Win32, DWM, HiDPI, Registry, and Security APIs —
//! no undocumented DWM internals, no Explorer patching, and no DLL injection.

pub(crate) mod dib;
pub mod dpi;
pub mod elevation;
pub mod keyboard;
pub mod passthrough;
pub mod settings;
pub mod window;

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Mutex, MutexGuard};

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};

/// Encodes a Rust string slice as a null-terminated UTF-16 buffer for Win32 `*W` APIs.
#[inline]
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RAII wrapper around a Win32 kernel `HANDLE` that closes it on drop.
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned, non-null, non-invalid kernel handle
            // acquired by the constructor and not closed elsewhere.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Locks a `Mutex`, recovering its inner guard if a prior thread panicked
/// instead of silently skipping state updates or wedging the daemon.
#[inline]
pub(crate) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

thread_local! {
    static IN_FFI_CATCH: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` when the current thread is executing inside
/// [`catch_ffi_unwind`], so the global panic hook avoids slow file I/O,
/// cross-process Win32 calls, or tearing down the daemon for panics that are
/// cleanly caught at a hook/window-proc boundary.
#[inline]
pub(crate) fn is_in_ffi_catch() -> bool {
    IN_FFI_CATCH.with(Cell::get)
}

/// Runs `f` inside `std::panic::catch_unwind` at an `extern "system"` FFI
/// boundary so a Rust panic can never unwind across Win32 callbacks (which
/// would abort the process without running `SettingsGuard`/`ConcealGuard` drops).
#[inline]
pub(crate) fn catch_ffi_unwind<R>(default: R, f: impl FnOnce() -> R) -> R {
    struct ResetGuard(bool);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            IN_FFI_CATCH.with(|flag| flag.set(self.0));
        }
    }
    let prev = IN_FFI_CATCH.with(|flag| flag.replace(true));
    let _reset = ResetGuard(prev);
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(default)
}

/// Returns `true` if the user's primary mouse button is currently pressed,
/// respecting Windows' left-handed swapped-buttons setting (`SM_SWAPBUTTON`).
#[inline]
pub(crate) fn primary_mouse_button_down() -> bool {
    // SAFETY: `GetSystemMetrics` and `GetAsyncKeyState` are pure read-only
    // Win32 queries with no pointer or handle preconditions.
    unsafe {
        let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON.0
        } else {
            VK_LBUTTON.0
        };
        (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0
    }
}

pub use dpi::{
    dpi_for_monitor, dpi_for_window, enable_per_monitor_dpi_v2, enumerate_monitors,
    monitor_for_point, monitor_for_window, monitor_index_for_point, monitor_index_for_window,
    monitor_info_from_handle, primary_monitor, rect_from_win32, rect_to_win32, virtual_screen_rect,
    DEFAULT_DPI,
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
    place_window_with_monitors, place_window_with_restore, raw_rect, resolve_maximized_normal_rect,
    restore_all_window_corners, restore_window_corners, set_snapped_corners,
    set_window_visible_rect, sync_maximized_normal_rect, visible_frame_border_thickness,
    visible_rect, window_class_name, window_title, FrameInsets, PlacementResult, TransitionGuard,
    MAX_VISIBLE_BORDER_COMPENSATION_PX,
};
