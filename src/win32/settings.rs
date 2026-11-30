//! Crash-safe, reversible disabling of Windows native snapping, Snap Bar,
//! Snap Assist flyout, and related Explorer Advanced settings.
//!
//! Original values are persisted to
//! `%LOCALAPPDATA%\WindowsWindowSnapping\saved-settings.json` BEFORE any OS
//! setting is modified. On restart after a crash, existing saved originals are
//! never overwritten. On restore, only keys that still match what we wrote are
//! restored (user modifications made in the meantime are preserved).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use serde_json::json;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    BOOL, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
    REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW, PostThreadMessageW,
    SendMessageTimeoutW, SystemParametersInfoW, TranslateMessage, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MOVESIZESTART, HWND_BROADCAST, MSG, PM_NOREMOVE, SMTO_ABORTIFHUNG,
    SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETDOCKMOVING, SPI_GETSNAPSIZING,
    SPI_GETWINARRANGING, SPI_SETDOCKMOVING, SPI_SETSNAPSIZING, SPI_SETWINARRANGING,
    SYSTEM_PARAMETERS_INFO_ACTION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_QUIT, WM_SETTINGCHANGE,
};

use crate::core::trace::Tracer;
use crate::win32::elevation::is_elevated;
use crate::win32::window::is_foreground_elevated_inaccessible;

const EXPLORER_ADVANCED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
const CONTROL_PANEL_DESKTOP_KEY: &str = r"Control Panel\Desktop";
const WINDOW_ARRANGEMENT_VALUE: &str = "WindowArrangementActive";

/// Default mode for [`SettingsGuard::apply`]: disable `SPI_SETWINARRANGING`
/// alongside `SPI_SETDOCKMOVING`, `SPI_SETSNAPSIZING`, and Explorer Advanced
/// Snap keys so Windows 11 Snap Assist, Snap Bar, and Snap Layouts flyouts are
/// guaranteed disabled live without restarting Explorer.
pub const DEFAULT_FULL_DISABLE_SNAP: bool = true;

/// Explorer Advanced DWORD values disabled in default and full modes.
pub const EXPLORER_ADVANCED_DWORD_VALUES: &[&str] = &[
    "EnableSnapBar",
    "EnableSnapAssistFlyout",
    "SnapAssist",
    "SnapFill",
    "JointResize",
];

/// Snapshot of the current Windows snap settings (useful for `wws status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapSettingsSnapshot {
    pub dock_moving: Option<bool>,
    pub snap_sizing: Option<bool>,
    pub win_arranging: Option<bool>,
    pub window_arrangement_active: Option<String>,
    pub explorer_advanced: BTreeMap<String, Option<u32>>,
}

/// Explicit representation of a captured `REG_SZ` registry value so
/// "not captured" (`None`) and "captured as originally absent"
/// (`Some(SavedRegSz::Absent)`) survive JSON round-trips without double-`Option`
/// null collapse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum SavedRegSz {
    Absent,
    Value(String),
}

/// Original values persisted before we modify anything.
///
/// Outer `Option` indicates whether this setting was captured by us.
/// For `explorer_advanced`, map key presence indicates capture and `None`
/// indicates the DWORD was originally absent (meaning restore deletes it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dock_moving: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap_sizing: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub win_arranging: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_arrangement_active: Option<SavedRegSz>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub explorer_advanced: BTreeMap<String, Option<u32>>,
}

impl SavedSettings {
    pub fn is_empty(&self) -> bool {
        self.dock_moving.is_none()
            && self.snap_sizing.is_none()
            && self.win_arranging.is_none()
            && self.window_arrangement_active.is_none()
            && self.explorer_advanced.is_empty()
    }
}

/// Trait abstracting OS settings I/O so backup/restore logic can be thoroughly
/// unit-tested without mutating host Windows settings.
pub(crate) trait SettingsBackend {
    fn get_spi_bool(&self, action: SYSTEM_PARAMETERS_INFO_ACTION) -> Result<bool, String>;
    fn set_spi_bool(&self, action: SYSTEM_PARAMETERS_INFO_ACTION, value: bool)
        -> Result<(), String>;
    fn get_hkcu_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String>;
    fn set_hkcu_dword(&self, subkey: &str, name: &str, value: u32) -> Result<(), String>;
    fn delete_hkcu_value(&self, subkey: &str, name: &str) -> Result<(), String>;
    fn get_hkcu_sz(&self, subkey: &str, name: &str) -> Result<Option<String>, String>;
    fn set_hkcu_sz(&self, subkey: &str, name: &str, value: &str) -> Result<(), String>;
    fn broadcast_setting_change(&self);
}

struct Win32SettingsBackend {
    broadcast_changes: bool,
}

impl Win32SettingsBackend {
    const LIVE: Self = Self {
        broadcast_changes: true,
    };
    const QUIET: Self = Self {
        broadcast_changes: false,
    };
}

impl SettingsBackend for Win32SettingsBackend {
    fn get_spi_bool(&self, action: SYSTEM_PARAMETERS_INFO_ACTION) -> Result<bool, String> {
        let mut val = BOOL(0);
        unsafe {
            SystemParametersInfoW(
                action,
                0,
                Some((&mut val as *mut BOOL).cast::<c_void>()),
                Default::default(),
            )
            .map_err(|e| format!("SystemParametersInfoW(get {:?}) failed: {e}", action.0))?;
        }
        Ok(val.as_bool())
    }

    fn set_spi_bool(
        &self,
        action: SYSTEM_PARAMETERS_INFO_ACTION,
        value: bool,
    ) -> Result<(), String> {
        // Legacy (< 0x1000) SPI_SET* boolean actions (SPI_SETWINARRANGING 0x0083,
        // SPI_SETSNAPSIZING 0x008F, SPI_SETDOCKMOVING 0x0091) read the boolean
        // from `uiParam` with `pvParam = None`.
        let flags = if self.broadcast_changes {
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE
        } else {
            SPIF_UPDATEINIFILE
        };
        unsafe {
            SystemParametersInfoW(action, u32::from(value), None, flags)
                .map_err(|e| format!("SystemParametersInfoW(set {:?}={value}) failed: {e}", action.0))
        }
    }

    fn get_hkcu_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String> {
        let key = match open_hkcu_key(subkey, KEY_QUERY_VALUE)? {
            Some(k) => k,
            None => return Ok(None),
        };
        let wide_name = to_wide(name);
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_VALUE_TYPE(0);
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut reg_type),
                Some((&mut value as *mut u32).cast::<u8>()),
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW({subkey}\\{name}) failed with code {}",
                status.0
            ));
        }
        if reg_type != REG_DWORD {
            return Err(format!(
                "RegQueryValueExW({subkey}\\{name}) unexpected type {}",
                reg_type.0
            ));
        }
        Ok(Some(value))
    }

    fn set_hkcu_dword(&self, subkey: &str, name: &str, value: u32) -> Result<(), String> {
        let key = create_hkcu_key(subkey, KEY_SET_VALUE)?;
        let wide_name = to_wide(name);
        let bytes = value.to_le_bytes();
        let status = unsafe {
            RegSetValueExW(
                key.0,
                PCWSTR(wide_name.as_ptr()),
                0,
                REG_DWORD,
                Some(&bytes),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW({subkey}\\{name}={value}) failed with code {}",
                status.0
            ));
        }
        Ok(())
    }

    fn delete_hkcu_value(&self, subkey: &str, name: &str) -> Result<(), String> {
        let key = match open_hkcu_key(subkey, KEY_SET_VALUE)? {
            Some(k) => k,
            None => return Ok(()),
        };
        let wide_name = to_wide(name);
        let status = unsafe { RegDeleteValueW(key.0, PCWSTR(wide_name.as_ptr())) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!(
                "RegDeleteValueW({subkey}\\{name}) failed with code {}",
                status.0
            ))
        }
    }

    fn get_hkcu_sz(&self, subkey: &str, name: &str) -> Result<Option<String>, String> {
        let key = match open_hkcu_key(subkey, KEY_QUERY_VALUE)? {
            Some(k) => k,
            None => return Ok(None),
        };
        let wide_name = to_wide(name);
        let mut size: u32 = 0;
        let mut reg_type = REG_VALUE_TYPE(0);
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut reg_type),
                None,
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW(size {subkey}\\{name}) failed with code {}",
                status.0
            ));
        }
        if reg_type != REG_SZ {
            return Err(format!(
                "RegQueryValueExW({subkey}\\{name}) unexpected type {}",
                reg_type.0
            ));
        }
        if size == 0 {
            return Ok(Some(String::new()));
        }
        let mut buf: Vec<u16> = vec![0u16; (size as usize).div_ceil(2)];
        let mut byte_len = (buf.len() * 2) as u32;
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut reg_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut byte_len),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW(read {subkey}\\{name}) failed with code {}",
                status.0
            ));
        }
        let u16_len = (byte_len as usize) / 2;
        let slice = &buf[..u16_len.min(buf.len())];
        let trimmed = match slice.iter().position(|&c| c == 0) {
            Some(pos) => &slice[..pos],
            None => slice,
        };
        Ok(Some(String::from_utf16_lossy(trimmed)))
    }

    fn set_hkcu_sz(&self, subkey: &str, name: &str, value: &str) -> Result<(), String> {
        let key = create_hkcu_key(subkey, KEY_SET_VALUE)?;
        let wide_name = to_wide(name);
        let wide_val = to_wide(value);
        let byte_slice = unsafe {
            std::slice::from_raw_parts(wide_val.as_ptr().cast::<u8>(), wide_val.len() * 2)
        };
        let status = unsafe {
            RegSetValueExW(
                key.0,
                PCWSTR(wide_name.as_ptr()),
                0,
                REG_SZ,
                Some(byte_slice),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!(
                "RegSetValueExW({subkey}\\{name}={value}) failed with code {}",
                status.0
            ));
        }
        Ok(())
    }

    fn broadcast_setting_change(&self) {
        if !self.broadcast_changes {
            return;
        }
        for area_name in ["WindowArrangement", "TraySettings"] {
            let area = to_wide(area_name);
            unsafe {
                let _ = SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    WPARAM(0),
                    LPARAM(area.as_ptr() as isize),
                    SMTO_ABORTIFHUNG,
                    500,
                    None,
                );
            }
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_hkcu_key(
    subkey: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<Option<OwnedRegKey>, String> {
    let wide = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            0,
            access,
            &mut hkey,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "RegOpenKeyExW({subkey}) failed with code {}",
            status.0
        ));
    }
    Ok(Some(OwnedRegKey(hkey)))
}

fn create_hkcu_key(
    subkey: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<OwnedRegKey, String> {
    let wide = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            access,
            None,
            &mut hkey,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "RegCreateKeyExW({subkey}) failed with code {}",
            status.0
        ));
    }
    Ok(OwnedRegKey(hkey))
}

/// Returns the default crash-recovery backup path:
/// `%LOCALAPPDATA%\WindowsWindowSnapping\saved-settings.json`.
pub fn default_backup_path() -> Result<PathBuf, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "LOCALAPPDATA environment variable is not set".to_string())?;
    Ok(PathBuf::from(local_app_data)
        .join("WindowsWindowSnapping")
        .join("saved-settings.json"))
}

/// Returns `true` if a saved-settings backup file currently exists on disk.
pub fn has_saved_backup() -> bool {
    default_backup_path().map(|p| p.exists()).unwrap_or(false)
}

/// Reads the live Windows snap settings from SPI and HKCU.
pub fn read_current_snap_settings() -> SnapSettingsSnapshot {
    let backend = Win32SettingsBackend::LIVE;
    let mut explorer_advanced = BTreeMap::new();
    for &name in EXPLORER_ADVANCED_DWORD_VALUES {
        let val = backend
            .get_hkcu_dword(EXPLORER_ADVANCED_KEY, name)
            .ok()
            .flatten();
        explorer_advanced.insert(name.to_string(), val);
    }
    SnapSettingsSnapshot {
        dock_moving: backend.get_spi_bool(SPI_GETDOCKMOVING).ok(),
        snap_sizing: backend.get_spi_bool(SPI_GETSNAPSIZING).ok(),
        win_arranging: backend.get_spi_bool(SPI_GETWINARRANGING).ok(),
        window_arrangement_active: backend
            .get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
            .ok()
            .flatten(),
        explorer_advanced,
    }
}

fn load_saved(path: &Path) -> Result<Option<SavedSettings>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read backup {}: {e}", path.display()))?;
    let parsed: SavedSettings = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse backup {}: {e}", path.display()))?;
    Ok(Some(parsed))
}

fn save_atomic(path: &Path, saved: &SavedSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(saved)
        .map_err(|e| format!("failed to serialize saved settings: {e}"))?;
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, &json)
        .map_err(|e| format!("failed to write temp backup {}: {e}", tmp_path.display()))?;
    if let Err(rename_err) = fs::rename(&tmp_path, path) {
        // Fallback if rename fails on an unusual filesystem
        fs::write(path, &json).map_err(|e| {
            format!(
                "failed to replace backup {} (rename: {rename_err}; write: {e})",
                path.display()
            )
        })?;
        let _ = fs::remove_file(&tmp_path);
    }
    Ok(())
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

pub(crate) fn apply_with_backend(
    backend: &dyn SettingsBackend,
    path: &Path,
    full_disable_snap: bool,
) -> Result<PassthroughFlags, String> {
    // 1. Load existing backup if present (e.g. restart after crash) and NEVER
    //    overwrite any already-recorded original values.
    let mut saved = load_saved(path)?.unwrap_or_default();

    if saved.dock_moving.is_none() {
        saved.dock_moving = Some(backend.get_spi_bool(SPI_GETDOCKMOVING)?);
    }
    if saved.snap_sizing.is_none() {
        saved.snap_sizing = Some(backend.get_spi_bool(SPI_GETSNAPSIZING)?);
    }
    for &name in EXPLORER_ADVANCED_DWORD_VALUES {
        if !saved.explorer_advanced.contains_key(name) {
            let orig = backend.get_hkcu_dword(EXPLORER_ADVANCED_KEY, name)?;
            saved.explorer_advanced.insert(name.to_string(), orig);
        }
    }
    if full_disable_snap {
        if saved.win_arranging.is_none() {
            saved.win_arranging = Some(backend.get_spi_bool(SPI_GETWINARRANGING)?);
        }
        if saved.window_arrangement_active.is_none() {
            let orig = backend.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)?;
            saved.window_arrangement_active = Some(match orig {
                Some(v) => SavedRegSz::Value(v),
                None => SavedRegSz::Absent,
            });
        }
    }

    let passthrough = PassthroughFlags {
        win_arranging: full_disable_snap && saved.win_arranging == Some(true),
        dock_moving: saved.dock_moving == Some(true),
        snap_sizing: saved.snap_sizing == Some(true),
    };

    // 2. Persist ALL originals BEFORE mutating a single OS setting.
    save_atomic(path, &saved)?;

    // 3. Apply disabled settings. If any write fails mid-way, attempt immediate
    //    rollback using the already-persisted backup so the OS is not left
    //    half-modified.
    let apply_result: Result<(), String> = (|| {
        backend.set_spi_bool(SPI_SETDOCKMOVING, false)?;
        backend.set_spi_bool(SPI_SETSNAPSIZING, false)?;
        for &name in EXPLORER_ADVANCED_DWORD_VALUES {
            backend.set_hkcu_dword(EXPLORER_ADVANCED_KEY, name, 0)?;
        }
        if full_disable_snap {
            backend.set_spi_bool(SPI_SETWINARRANGING, false)?;
            backend.set_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE, "0")?;
        }
        Ok(())
    })();

    if let Err(err) = apply_result {
        let _ = restore_with_backend(backend, path);
        return Err(err);
    }
    backend.broadcast_setting_change();
    Ok(passthrough)
}

pub(crate) fn restore_with_backend(
    backend: &dyn SettingsBackend,
    path: &Path,
) -> Result<bool, String> {
    let saved = match load_saved(path)? {
        Some(s) => s,
        None => return Ok(false),
    };

    let mut remaining = SavedSettings::default();
    let mut errors: Vec<String> = Vec::new();
    let mut changed_any = false;

    // Restore SPI_SETWINARRANGING first so Windows accepts re-enabling
    // SPI_SETDOCKMOVING / SPI_SETSNAPSIZING when window arrangement was off.
    if let Some(orig) = saved.win_arranging {
        match backend.get_spi_bool(SPI_GETWINARRANGING) {
            Ok(current) if !current => {
                if orig != current {
                    if let Err(e) = backend.set_spi_bool(SPI_SETWINARRANGING, orig) {
                        remaining.win_arranging = Some(orig);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
            }
            Ok(_) => {
                // User manually re-enabled it; respect their setting.
            }
            Err(e) => {
                remaining.win_arranging = Some(orig);
                errors.push(e);
            }
        }
    }

    if let Some(orig_sz) = saved.window_arrangement_active.clone() {
        match backend.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE) {
            Ok(current) if current.as_deref() == Some("0") => {
                let res = match &orig_sz {
                    SavedRegSz::Value(orig_val) if orig_val != "0" => backend.set_hkcu_sz(
                        CONTROL_PANEL_DESKTOP_KEY,
                        WINDOW_ARRANGEMENT_VALUE,
                        orig_val,
                    ),
                    SavedRegSz::Value(_) => Ok(()),
                    SavedRegSz::Absent => backend
                        .delete_hkcu_value(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE),
                };
                if let Err(e) = res {
                    remaining.window_arrangement_active = Some(orig_sz);
                    errors.push(e);
                } else {
                    changed_any = true;
                }
            }
            Ok(_) => {
                // Already restored by SPI_SETWINARRANGING or changed by user.
            }
            Err(e) => {
                remaining.window_arrangement_active = Some(orig_sz);
                errors.push(e);
            }
        }
    }

    if let Some(orig) = saved.dock_moving {
        match backend.get_spi_bool(SPI_GETDOCKMOVING) {
            Ok(current) if !current => {
                if orig != current {
                    if let Err(e) = backend.set_spi_bool(SPI_SETDOCKMOVING, orig) {
                        remaining.dock_moving = Some(orig);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                remaining.dock_moving = Some(orig);
                errors.push(e);
            }
        }
    }

    if let Some(orig) = saved.snap_sizing {
        match backend.get_spi_bool(SPI_GETSNAPSIZING) {
            Ok(current) if !current => {
                if orig != current {
                    if let Err(e) = backend.set_spi_bool(SPI_SETSNAPSIZING, orig) {
                        remaining.snap_sizing = Some(orig);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                remaining.snap_sizing = Some(orig);
                errors.push(e);
            }
        }
    }

    for (name, orig_opt) in &saved.explorer_advanced {
        match backend.get_hkcu_dword(EXPLORER_ADVANCED_KEY, name) {
            Ok(Some(0)) => {
                let res = match orig_opt {
                    Some(orig_val) if *orig_val != 0 => {
                        backend.set_hkcu_dword(EXPLORER_ADVANCED_KEY, name, *orig_val)
                    }
                    Some(_) => Ok(()),
                    None => backend.delete_hkcu_value(EXPLORER_ADVANCED_KEY, name),
                };
                if let Err(e) = res {
                    remaining.explorer_advanced.insert(name.clone(), *orig_opt);
                    errors.push(e);
                } else {
                    changed_any = true;
                }
            }
            Ok(_) => {
                // User changed the value away from 0 (or deleted it); leave theirs intact.
            }
            Err(e) => {
                remaining.explorer_advanced.insert(name.clone(), *orig_opt);
                errors.push(e);
            }
        }
    }

    if changed_any {
        backend.broadcast_setting_change();
    }

    if remaining.is_empty() {
        let _ = fs::remove_file(path);
        Ok(true)
    } else {
        let _ = save_atomic(path, &remaining);
        Err(format!(
            "partial settings restore; remaining entries kept in {}: {}",
            path.display(),
            errors.join("; ")
        ))
    }
}

/// Restores any settings saved in the default backup file (`wws restore-settings`).
///
/// Returns `Ok(true)` if a backup file existed and was fully restored, or
/// `Ok(false)` if no backup file existed.
pub fn restore_saved_settings() -> Result<bool, String> {
    let path = default_backup_path()?;
    restore_with_backend(&Win32SettingsBackend::LIVE, &path)
}

/// RAII guard that disables Windows native snapping while alive and restores
/// original values cleanly on `restore()` or `Drop`.
pub struct SettingsGuard {
    path: PathBuf,
    active: bool,
    quiet_on_drop: bool,
    passthrough_flags: PassthroughFlags,
}

impl SettingsGuard {
    /// Applies the recommended default snap-disable settings
    /// ([`DEFAULT_FULL_DISABLE_SNAP`] = `true`).
    pub fn apply_default() -> Result<Self, String> {
        Self::apply(DEFAULT_FULL_DISABLE_SNAP)
    }

    /// Persists current settings (without overwriting any existing crash backup)
    /// and disables Windows native snapping.
    pub fn apply(full_disable_snap: bool) -> Result<Self, String> {
        let path = default_backup_path()?;
        Self::apply_with_path(path, full_disable_snap)
    }

    /// Same as [`Self::apply`], using a custom backup file path.
    pub fn apply_with_path(path: PathBuf, full_disable_snap: bool) -> Result<Self, String> {
        let passthrough_flags =
            apply_with_backend(&Win32SettingsBackend::LIVE, &path, full_disable_snap)?;
        Ok(Self {
            path,
            active: true,
            quiet_on_drop: false,
            passthrough_flags,
        })
    }

    /// Returns which native Windows SPI snap flags were originally enabled and
    /// may be temporarily restored in-memory while an elevated window is focused
    /// on a non-elevated install.
    pub fn passthrough_flags(&self) -> PassthroughFlags {
        self.passthrough_flags
    }

    /// Explicitly restores original settings, broadcasts `WM_SETTINGCHANGE`,
    /// and deletes the backup file if all keys were cleanly restored.
    pub fn restore(&mut self) -> Result<(), String> {
        self.restore_inner(true)
    }

    /// Restores original settings to the registry/INI without `SPIF_SENDCHANGE`
    /// or `HWND_BROADCAST` (used during Windows logoff/shutdown so teardown
    /// finishes in milliseconds without stalling on shutting-down windows).
    pub fn restore_quiet(&mut self) -> Result<(), String> {
        self.quiet_on_drop = true;
        self.restore_inner(false)
    }

    fn restore_inner(&mut self, broadcast: bool) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        let backend = if broadcast {
            &Win32SettingsBackend::LIVE
        } else {
            &Win32SettingsBackend::QUIET
        };
        let res = restore_with_backend(backend, &self.path);
        match res {
            Ok(_) => {
                self.active = false;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Returns the backup file path managed by this guard.
    pub fn backup_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SettingsGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.restore_inner(!self.quiet_on_drop);
        }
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

struct PassthroughThreadState {
    controller: PassthroughController<VolatileWin32SpiBackend>,
    tracer: Arc<Tracer>,
}

thread_local! {
    static PASSTHROUGH_STATE: RefCell<Option<PassthroughThreadState>> = const { RefCell::new(None) };
}

fn evaluate_passthrough_for_hwnd(hwnd: HWND) {
    let elevated_target = !hwnd.0.is_null() && is_foreground_elevated_inaccessible(hwnd);
    PASSTHROUGH_STATE.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            if state.controller.set_elevated_focus(elevated_target) {
                state.tracer.trace(
                    "elevated-snap-passthrough",
                    json!({
                        "active": elevated_target,
                        "hwnd": hwnd.0 as isize,
                    }),
                );
            }
        }
    });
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
    if event == EVENT_SYSTEM_FOREGROUND || event == EVENT_SYSTEM_MOVESIZESTART {
        evaluate_passthrough_for_hwnd(hwnd);
    }
}

/// RAII focus watcher that temporarily restores regular Windows snapping
/// (volatile in-memory SPI flags only) while an elevated window has focus on a
/// non-elevated (`-Standard`) install, and re-disables it as soon as focus
/// returns to a normal app.
///
/// Must be stopped/dropped BEFORE [`SettingsGuard::restore`].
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
                unsafe {
                    let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }

                PASSTHROUGH_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(PassthroughThreadState {
                        controller: PassthroughController::new(flags, VolatileWin32SpiBackend),
                        tracer,
                    });
                });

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

                if hook_fg.is_invalid() && hook_move.is_invalid() {
                    PASSTHROUGH_STATE.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    let _ = ready_tx.send(Err("SetWinEventHook failed".to_string()));
                    return;
                }

                // Sync initial state against whichever window is currently focused.
                let initial_fg = unsafe { GetForegroundWindow() };
                evaluate_passthrough_for_hwnd(initial_fg);

                let tid = unsafe { GetCurrentThreadId() };
                let _ = ready_tx.send(Ok(tid));

                loop {
                    let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                unsafe {
                    if !hook_fg.is_invalid() {
                        let _ = UnhookWinEvent(hook_fg);
                    }
                    if !hook_move.is_invalid() {
                        let _ = UnhookWinEvent(hook_move);
                    }
                }

                // Ensure volatile SPI flags return to disabled BEFORE
                // SettingsGuard::restore inspects them.
                PASSTHROUGH_STATE.with(|cell| {
                    if let Some(mut state) = cell.borrow_mut().take() {
                        state.controller.set_elevated_focus(false);
                    }
                });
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

    struct MockBackend {
        spi: RefCell<BTreeMap<u32, bool>>,
        dwords: RefCell<BTreeMap<(String, String), u32>>,
        sz: RefCell<BTreeMap<(String, String), String>>,
        broadcasts: RefCell<usize>,
    }

    impl MockBackend {
        fn new_default_win11() -> Self {
            let mut spi = BTreeMap::new();
            spi.insert(SPI_GETDOCKMOVING.0, true);
            spi.insert(SPI_GETSNAPSIZING.0, true);
            spi.insert(SPI_GETWINARRANGING.0, true);

            let mut dwords = BTreeMap::new();
            dwords.insert((EXPLORER_ADVANCED_KEY.into(), "EnableSnapBar".into()), 1);
            dwords.insert(
                (
                    EXPLORER_ADVANCED_KEY.into(),
                    "EnableSnapAssistFlyout".into(),
                ),
                1,
            );
            dwords.insert((EXPLORER_ADVANCED_KEY.into(), "SnapAssist".into()), 1);
            // Leave SnapFill and JointResize absent to test delete-on-restore.

            let mut sz = BTreeMap::new();
            sz.insert(
                (
                    CONTROL_PANEL_DESKTOP_KEY.into(),
                    WINDOW_ARRANGEMENT_VALUE.into(),
                ),
                "1".into(),
            );

            Self {
                spi: RefCell::new(spi),
                dwords: RefCell::new(dwords),
                sz: RefCell::new(sz),
                broadcasts: RefCell::new(0),
            }
        }

        fn spi_key(action: SYSTEM_PARAMETERS_INFO_ACTION) -> u32 {
            match action {
                SPI_SETDOCKMOVING => SPI_GETDOCKMOVING.0,
                SPI_SETSNAPSIZING => SPI_GETSNAPSIZING.0,
                SPI_SETWINARRANGING => SPI_GETWINARRANGING.0,
                other => other.0,
            }
        }
    }

    impl SettingsBackend for MockBackend {
        fn get_spi_bool(&self, action: SYSTEM_PARAMETERS_INFO_ACTION) -> Result<bool, String> {
            Ok(*self
                .spi
                .borrow()
                .get(&Self::spi_key(action))
                .unwrap_or(&false))
        }

        fn set_spi_bool(
            &self,
            action: SYSTEM_PARAMETERS_INFO_ACTION,
            value: bool,
        ) -> Result<(), String> {
            self.spi.borrow_mut().insert(Self::spi_key(action), value);
            Ok(())
        }

        fn get_hkcu_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String> {
            Ok(self
                .dwords
                .borrow()
                .get(&(subkey.into(), name.into()))
                .copied())
        }

        fn set_hkcu_dword(&self, subkey: &str, name: &str, value: u32) -> Result<(), String> {
            self.dwords
                .borrow_mut()
                .insert((subkey.into(), name.into()), value);
            Ok(())
        }

        fn delete_hkcu_value(&self, subkey: &str, name: &str) -> Result<(), String> {
            self.dwords
                .borrow_mut()
                .remove(&(subkey.into(), name.into()));
            self.sz.borrow_mut().remove(&(subkey.into(), name.into()));
            Ok(())
        }

        fn get_hkcu_sz(&self, subkey: &str, name: &str) -> Result<Option<String>, String> {
            Ok(self
                .sz
                .borrow()
                .get(&(subkey.into(), name.into()))
                .cloned())
        }

        fn set_hkcu_sz(&self, subkey: &str, name: &str, value: &str) -> Result<(), String> {
            self.sz
                .borrow_mut()
                .insert((subkey.into(), name.into()), value.into());
            Ok(())
        }

        fn broadcast_setting_change(&self) {
            *self.broadcasts.borrow_mut() += 1;
        }
    }

    fn temp_backup_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wws_test_{tag}_{}.json",
            std::process::id()
        ))
    }

    #[test]
    fn round_trip_default_and_crash_restart_preserves_originals() {
        let path = temp_backup_path("roundtrip");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();

        // First apply (default mode)
        apply_with_backend(&mock, &path, false).unwrap();
        assert!(path.exists());
        assert!(!mock.get_spi_bool(SPI_GETDOCKMOVING).unwrap());
        assert!(!mock.get_spi_bool(SPI_GETSNAPSIZING).unwrap());
        assert!(mock.get_spi_bool(SPI_GETWINARRANGING).unwrap());
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar")
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "SnapFill")
                .unwrap(),
            Some(0)
        );

        // Simulate crash + restart (now with full_disable_snap = true):
        // Existing saved originals MUST NOT be overwritten with 0/false!
        apply_with_backend(&mock, &path, true).unwrap();
        assert!(!mock.get_spi_bool(SPI_GETWINARRANGING).unwrap());

        // Restore must bring back original true/1 values and delete absent keys
        let restored = restore_with_backend(&mock, &path).unwrap();
        assert!(restored);
        assert!(!path.exists());
        assert!(mock.get_spi_bool(SPI_GETDOCKMOVING).unwrap());
        assert!(mock.get_spi_bool(SPI_GETSNAPSIZING).unwrap());
        assert!(mock.get_spi_bool(SPI_GETWINARRANGING).unwrap());
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar")
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "SnapFill")
                .unwrap(),
            None
        );
    }

    #[test]
    fn restore_respects_user_changes_made_while_running() {
        let path = temp_backup_path("user_edit");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();

        apply_with_backend(&mock, &path, false).unwrap();
        // User manually changes EnableSnapBar to 2 while running
        mock.set_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar", 2)
            .unwrap();

        restore_with_backend(&mock, &path).unwrap();
        assert!(!path.exists());
        // User's value 2 must NOT be clobbered back to 1
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar")
                .unwrap(),
            Some(2)
        );
        // Untouched key is restored to 1
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "SnapAssist")
                .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn full_disable_preserves_absent_window_arrangement_across_crash_restart() {
        let path = temp_backup_path("absent_waa");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();
        // Start with WindowArrangementActive absent from HKCU\Control Panel\Desktop.
        mock.delete_hkcu_value(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
            .unwrap();

        // First apply in full_disable_snap mode writes "0" and persists Absent.
        apply_with_backend(&mock, &path, true).unwrap();
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                .unwrap()
                .as_deref(),
            Some("0")
        );

        // Simulate crash + restart in full_disable_snap mode: reloaded JSON must
        // preserve SavedRegSz::Absent and NOT overwrite it with "0".
        apply_with_backend(&mock, &path, true).unwrap();
        let reloaded = load_saved(&path).unwrap().unwrap();
        assert_eq!(
            reloaded.window_arrangement_active,
            Some(SavedRegSz::Absent)
        );

        // Restore must delete WindowArrangementActive back to absent and remove backup.
        assert!(restore_with_backend(&mock, &path).unwrap());
        assert!(!path.exists());
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                .unwrap(),
            None
        );
    }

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

        // Redundant false before ever active emits zero SPI calls.
        assert!(!ctrl.set_elevated_focus(false));
        assert!(ctrl.backend.calls.borrow().is_empty());

        // Entering elevated focus enables SPI_SETWINARRANGING first, then dock/snap.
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

        // Redundant true emits zero extra calls.
        ctrl.backend.calls.borrow_mut().clear();
        assert!(!ctrl.set_elevated_focus(true));
        assert!(ctrl.backend.calls.borrow().is_empty());

        // Leaving elevated focus disables dock/snap first, then SPI_SETWINARRANGING last.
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
    fn passthrough_controller_respects_user_originally_disabled_flags() {
        let path = temp_backup_path("partial_passthrough");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();
        mock.set_spi_bool(SPI_SETSNAPSIZING, false).unwrap();

        let flags = apply_with_backend(&mock, &path, true).unwrap();
        assert_eq!(
            flags,
            PassthroughFlags {
                win_arranging: true,
                dock_moving: true,
                snap_sizing: false,
            }
        );

        let mut ctrl = PassthroughController::new(flags, RecordingSpiBackend::new());
        assert!(ctrl.set_elevated_focus(true));
        assert_eq!(
            *ctrl.backend.calls.borrow(),
            vec![
                (SPI_SETWINARRANGING.0, true),
                (SPI_SETDOCKMOVING.0, true),
            ]
        );
        let _ = fs::remove_file(&path);
    }
}
