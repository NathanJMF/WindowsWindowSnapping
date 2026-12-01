//! Crash-safe, reversible disabling of Windows native snapping, Snap Bar,
//! Snap Assist flyout, and related Explorer Advanced settings.
//!
//! Original values are persisted to
//! `%LOCALAPPDATA%\WindowsWindowSnapping\saved-settings.json` BEFORE any OS
//! setting is modified. On restart after a crash, existing saved originals are
//! never overwritten. On restore, only keys that still match what we wrote (or
//! whose persisted registry backing still holds `"0"` after an interrupted
//! volatile passthrough session) are restored; user modifications made in the
//! meantime are preserved.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    BOOL, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, LPARAM, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, SystemParametersInfoW, HWND_BROADCAST, SMTO_ABORTIFHUNG, SPIF_SENDCHANGE,
    SPIF_UPDATEINIFILE, SPI_GETDOCKMOVING, SPI_GETSNAPSIZING, SPI_GETWINARRANGING,
    SPI_SETDOCKMOVING, SPI_SETSNAPSIZING, SPI_SETWINARRANGING, SYSTEM_PARAMETERS_INFO_ACTION,
    WM_SETTINGCHANGE,
};

pub use crate::win32::passthrough::{ElevatedSnapPassthrough, PassthroughFlags};
use crate::win32::to_wide_null;

const EXPLORER_ADVANCED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
const CONTROL_PANEL_DESKTOP_KEY: &str = r"Control Panel\Desktop";
const WINDOW_ARRANGEMENT_VALUE: &str = "WindowArrangementActive";
const DOCK_MOVING_VALUE: &str = "DockMoving";
const SNAP_SIZING_VALUE: &str = "SnapSizing";

static SAVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    fn set_spi_bool(
        &self,
        action: SYSTEM_PARAMETERS_INFO_ACTION,
        value: bool,
    ) -> Result<(), String>;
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
        // SAFETY: `val` is a valid stack `BOOL` out-parameter for boolean `SPI_GET*` queries.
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
        // SAFETY: Documented boolean `SPI_SET*` call with `uiParam = 0 | 1` and no pointer argument.
        unsafe {
            SystemParametersInfoW(action, u32::from(value), None, flags).map_err(|e| {
                format!(
                    "SystemParametersInfoW(set {:?}={value}) failed: {e}",
                    action.0
                )
            })
        }
    }

    fn get_hkcu_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String> {
        let Some(key) = open_hkcu_key(subkey, KEY_QUERY_VALUE)? else {
            return Ok(None);
        };
        let wide_name = to_wide_null(name);
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_VALUE_TYPE(0);
        // SAFETY: `key.0` is a live opened HKEY, `wide_name` is NUL-terminated UTF-16,
        // and `value` has size `size_of::<u32>()`.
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
        let wide_name = to_wide_null(name);
        let bytes = value.to_le_bytes();
        // SAFETY: `key.0` is an open writable HKEY, `wide_name` is NUL-terminated UTF-16,
        // and `bytes` is a 4-byte little-endian `REG_DWORD` payload.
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
        let Some(key) = open_hkcu_key(subkey, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let wide_name = to_wide_null(name);
        // SAFETY: `key.0` is open with `KEY_SET_VALUE` and `wide_name` is NUL-terminated.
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
        let Some(key) = open_hkcu_key(subkey, KEY_QUERY_VALUE)? else {
            return Ok(None);
        };
        let wide_name = to_wide_null(name);
        let mut size: u32 = 0;
        let mut reg_type = REG_VALUE_TYPE(0);
        // SAFETY: Querying required byte size with `lpData = None` on a live HKEY.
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

        // Retry on `ERROR_MORE_DATA` in case another process enlarged the value
        // between the size query and the read.
        for _ in 0..4 {
            let mut buf: Vec<u16> = vec![0u16; (size as usize).div_ceil(2)];
            let mut byte_len = (buf.len() * 2) as u32;
            // SAFETY: `buf` provides `byte_len` writable bytes for `RegQueryValueExW`.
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
            if status == ERROR_MORE_DATA {
                size = byte_len.max(size.saturating_mul(2));
                continue;
            }
            if status != ERROR_SUCCESS {
                return Err(format!(
                    "RegQueryValueExW(read {subkey}\\{name}) failed with code {}",
                    status.0
                ));
            }
            if reg_type != REG_SZ {
                return Err(format!(
                    "RegQueryValueExW(read {subkey}\\{name}) unexpected type {}",
                    reg_type.0
                ));
            }
            let u16_len = (byte_len as usize) / 2;
            let slice = &buf[..u16_len.min(buf.len())];
            let trimmed = match slice.iter().position(|&c| c == 0) {
                Some(pos) => &slice[..pos],
                None => slice,
            };
            return Ok(Some(String::from_utf16_lossy(trimmed)));
        }
        Err(format!(
            "RegQueryValueExW(read {subkey}\\{name}) exceeded ERROR_MORE_DATA retries"
        ))
    }

    fn set_hkcu_sz(&self, subkey: &str, name: &str, value: &str) -> Result<(), String> {
        let key = create_hkcu_key(subkey, KEY_SET_VALUE)?;
        let wide_name = to_wide_null(name);
        let wide_val = to_wide_null(value);
        // SAFETY: `wide_val` is a valid slice of `u16` initialized values whose raw
        // byte representation has length `wide_val.len() * 2`.
        let byte_slice = unsafe {
            std::slice::from_raw_parts(wide_val.as_ptr().cast::<u8>(), wide_val.len() * 2)
        };
        // SAFETY: `key.0` is open with `KEY_SET_VALUE`, `wide_name` is NUL-terminated,
        // and `byte_slice` holds NUL-terminated UTF-16 `REG_SZ` bytes.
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
            let area = to_wide_null(area_name);
            // SAFETY: `area` is NUL-terminated UTF-16 and stays live for the
            // synchronous `SendMessageTimeoutW` broadcast.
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
            // SAFETY: `self.0` was opened/created via `RegOpenKeyExW`/`RegCreateKeyExW`
            // and is exclusively owned by this guard.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

fn open_hkcu_key(
    subkey: &str,
    access: windows::Win32::System::Registry::REG_SAM_FLAGS,
) -> Result<Option<OwnedRegKey>, String> {
    let wide = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `wide` is NUL-terminated UTF-16 and `hkey` receives the opened handle.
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
    let wide = to_wide_null(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `wide` is NUL-terminated UTF-16 and `hkey` receives the created/opened handle.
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

enum BackupLoad {
    Missing,
    Loaded(SavedSettings),
    Corrupt(String),
}

fn load_saved(path: &Path) -> Result<BackupLoad, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BackupLoad::Missing),
        Err(e) => return Err(format!("failed to read backup {}: {e}", path.display())),
    };
    match serde_json::from_str::<SavedSettings>(&raw) {
        Ok(parsed) => Ok(BackupLoad::Loaded(parsed)),
        Err(e) => Ok(BackupLoad::Corrupt(format!(
            "failed to parse backup {}: {e}",
            path.display()
        ))),
    }
}

fn is_reparse_point(path: &Path) -> Result<bool, String> {
    let wide = to_wide_null(&path.to_string_lossy());
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path string.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Ok(false);
    }
    Ok((attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

fn quarantine_corrupt_backup(path: &Path) -> Result<(), String> {
    let corrupt_path = path.with_extension("json.corrupt");
    if is_reparse_point(&corrupt_path)? {
        return Err(format!(
            "refusing to overwrite reparse point {}",
            corrupt_path.display()
        ));
    }
    replace_file_atomic(path, &corrupt_path)
}

fn replace_file_atomic(tmp_path: &Path, dst_path: &Path) -> Result<(), String> {
    let wide_src = to_wide_null(&tmp_path.to_string_lossy());
    let wide_dst = to_wide_null(&dst_path.to_string_lossy());
    // SAFETY: Both path buffers are NUL-terminated UTF-16 strings; `MoveFileExW`
    // atomically replaces `dst_path` on the same volume with write-through flush.
    unsafe {
        MoveFileExW(
            PCWSTR(wide_src.as_ptr()),
            PCWSTR(wide_dst.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| {
        format!(
            "MoveFileExW({} -> {}) failed: {e}",
            tmp_path.display(),
            dst_path.display()
        )
    })
}

fn save_atomic(path: &Path, saved: &SavedSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir {}: {e}", parent.display()))?;
        if is_reparse_point(parent)? {
            return Err(format!(
                "refusing to write settings backup inside reparse-point directory {}",
                parent.display()
            ));
        }
    }
    if is_reparse_point(path)? {
        return Err(format!(
            "refusing to replace reparse-point backup file {}",
            path.display()
        ));
    }

    let json = serde_json::to_string_pretty(saved)
        .map_err(|e| format!("failed to serialize saved settings: {e}"))?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "saved-settings.json".to_string());
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    // Create the temp file exclusively (`create_new(true)`) with a unique name
    // so a pre-existing link/junction in a user-writable directory can never
    // redirect an elevated write into truncating an unintended file.
    let mut created = None;
    for attempt in 0..16u32 {
        let seq = SAVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate =
            path.with_file_name(format!("{file_name}.{pid}.{nanos:x}.{seq}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "failed to create temp backup {}: {e}",
                    candidate.display()
                ))
            }
        }
    }
    let (tmp_path, mut file) = created.ok_or_else(|| {
        format!(
            "failed to create unique temp backup beside {}",
            path.display()
        )
    })?;

    let write_res = (|| -> Result<(), String> {
        file.write_all(json.as_bytes())
            .map_err(|e| format!("failed to write temp backup {}: {e}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to fsync temp backup {}: {e}", tmp_path.display()))?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_file_atomic(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub(crate) fn apply_with_backend(
    backend: &dyn SettingsBackend,
    path: &Path,
    full_disable_snap: bool,
) -> Result<PassthroughFlags, String> {
    // 1. Load existing backup if present (e.g. restart after crash) and NEVER
    //    overwrite any already-recorded original values. Transient I/O errors
    //    fail startup instead of discarding the recovery baseline; only a
    //    genuinely unparseable JSON backup is quarantined (and verified moved).
    let mut saved = match load_saved(path)? {
        BackupLoad::Missing => SavedSettings::default(),
        BackupLoad::Loaded(existing) => existing,
        BackupLoad::Corrupt(err) => {
            eprintln!("wws: warning: quarantining corrupt settings backup ({err})");
            quarantine_corrupt_backup(path).map_err(|qe| {
                format!("corrupt settings backup ({err}) could not be quarantined: {qe}")
            })?;
            SavedSettings::default()
        }
    };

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

/// Restores a single SPI boolean setting, verifying BOTH the in-memory SPI flag
/// and its persisted `HKCU\Control Panel\Desktop` backing value so a crash
/// during volatile elevated-window passthrough (in-memory `true`, persisted
/// `"0"`) is never mistaken for a user re-enable.
#[allow(clippy::too_many_arguments)]
fn restore_spi_bool(
    backend: &dyn SettingsBackend,
    saved_orig: Option<bool>,
    get_action: SYSTEM_PARAMETERS_INFO_ACTION,
    set_action: SYSTEM_PARAMETERS_INFO_ACTION,
    persisted_value_name: &str,
    remaining_slot: &mut Option<bool>,
    errors: &mut Vec<String>,
    changed_any: &mut bool,
) {
    let Some(orig) = saved_orig else {
        return;
    };
    match backend.get_spi_bool(get_action) {
        Ok(current) => {
            let persisted_is_disabled = if orig && current {
                // In-memory SPI is `true`: distinguish a user re-enable
                // (persisted == "1") from a crash during volatile elevated
                // passthrough (persisted still == "0").
                match backend.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, persisted_value_name) {
                    Ok(val) => val.as_deref() == Some("0"),
                    Err(e) => {
                        *remaining_slot = Some(orig);
                        errors.push(e);
                        return;
                    }
                }
            } else {
                false
            };

            if (!current && orig != current) || persisted_is_disabled {
                if let Err(e) = backend.set_spi_bool(set_action, orig) {
                    *remaining_slot = Some(orig);
                    errors.push(e);
                } else {
                    *changed_any = true;
                }
            }
        }
        Err(e) => {
            *remaining_slot = Some(orig);
            errors.push(e);
        }
    }
}

pub(crate) fn restore_with_backend(
    backend: &dyn SettingsBackend,
    path: &Path,
) -> Result<bool, String> {
    let saved = match load_saved(path)? {
        BackupLoad::Missing => return Ok(false),
        BackupLoad::Loaded(saved) => saved,
        BackupLoad::Corrupt(err) => return Err(err),
    };

    let mut remaining = SavedSettings::default();
    let mut errors: Vec<String> = Vec::new();
    let mut changed_any = false;

    // Restore SPI_SETWINARRANGING first so Windows accepts re-enabling
    // SPI_SETDOCKMOVING / SPI_SETSNAPSIZING when window arrangement was off.
    restore_spi_bool(
        backend,
        saved.win_arranging,
        SPI_GETWINARRANGING,
        SPI_SETWINARRANGING,
        WINDOW_ARRANGEMENT_VALUE,
        &mut remaining.win_arranging,
        &mut errors,
        &mut changed_any,
    );

    if let Some(orig_sz) = saved.window_arrangement_active.clone() {
        match backend.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE) {
            Ok(current) if current.as_deref() == Some("0") => match &orig_sz {
                SavedRegSz::Value(orig_val) if orig_val != "0" => {
                    if let Err(e) = backend.set_hkcu_sz(
                        CONTROL_PANEL_DESKTOP_KEY,
                        WINDOW_ARRANGEMENT_VALUE,
                        orig_val,
                    ) {
                        remaining.window_arrangement_active = Some(orig_sz);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
                SavedRegSz::Value(_) => {}
                SavedRegSz::Absent => {
                    if let Err(e) = backend
                        .delete_hkcu_value(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                    {
                        remaining.window_arrangement_active = Some(orig_sz);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
            },
            Ok(_) => {
                // Already restored by SPI_SETWINARRANGING or changed by user.
            }
            Err(e) => {
                remaining.window_arrangement_active = Some(orig_sz);
                errors.push(e);
            }
        }
    }

    restore_spi_bool(
        backend,
        saved.dock_moving,
        SPI_GETDOCKMOVING,
        SPI_SETDOCKMOVING,
        DOCK_MOVING_VALUE,
        &mut remaining.dock_moving,
        &mut errors,
        &mut changed_any,
    );

    restore_spi_bool(
        backend,
        saved.snap_sizing,
        SPI_GETSNAPSIZING,
        SPI_SETSNAPSIZING,
        SNAP_SIZING_VALUE,
        &mut remaining.snap_sizing,
        &mut errors,
        &mut changed_any,
    );

    for (name, orig_opt) in &saved.explorer_advanced {
        // Defense in depth: only touch known allowlisted snap keys even if the
        // JSON backup file in `%LOCALAPPDATA%` was modified externally.
        if !EXPLORER_ADVANCED_DWORD_VALUES.contains(&name.as_str()) {
            continue;
        }
        match backend.get_hkcu_dword(EXPLORER_ADVANCED_KEY, name) {
            Ok(Some(0)) => match orig_opt {
                Some(orig_val) if *orig_val != 0 => {
                    if let Err(e) = backend.set_hkcu_dword(EXPLORER_ADVANCED_KEY, name, *orig_val) {
                        remaining.explorer_advanced.insert(name.clone(), *orig_opt);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
                Some(_) => {}
                None => {
                    if let Err(e) = backend.delete_hkcu_value(EXPLORER_ADVANCED_KEY, name) {
                        remaining.explorer_advanced.insert(name.clone(), *orig_opt);
                        errors.push(e);
                    } else {
                        changed_any = true;
                    }
                }
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockBackend {
        spi: RefCell<BTreeMap<u32, bool>>,
        dwords: RefCell<BTreeMap<(String, String), u32>>,
        sz: RefCell<BTreeMap<(String, String), String>>,
        broadcasts: RefCell<usize>,
        spi_writes: RefCell<Vec<(u32, bool)>>,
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
            sz.insert(
                (CONTROL_PANEL_DESKTOP_KEY.into(), DOCK_MOVING_VALUE.into()),
                "1".into(),
            );
            sz.insert(
                (CONTROL_PANEL_DESKTOP_KEY.into(), SNAP_SIZING_VALUE.into()),
                "1".into(),
            );

            Self {
                spi: RefCell::new(spi),
                dwords: RefCell::new(dwords),
                sz: RefCell::new(sz),
                broadcasts: RefCell::new(0),
                spi_writes: RefCell::new(Vec::new()),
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
            self.spi_writes.borrow_mut().push((action.0, value));
            let val_str = if value { "1" } else { "0" };
            match action {
                SPI_SETDOCKMOVING => {
                    self.sz.borrow_mut().insert(
                        (CONTROL_PANEL_DESKTOP_KEY.into(), DOCK_MOVING_VALUE.into()),
                        val_str.into(),
                    );
                }
                SPI_SETSNAPSIZING => {
                    self.sz.borrow_mut().insert(
                        (CONTROL_PANEL_DESKTOP_KEY.into(), SNAP_SIZING_VALUE.into()),
                        val_str.into(),
                    );
                }
                _ => {}
            }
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
            Ok(self.sz.borrow().get(&(subkey.into(), name.into())).cloned())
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
        std::env::temp_dir().join(format!("wws_test_{tag}_{}.json", std::process::id()))
    }

    #[test]
    fn round_trip_default_and_crash_restart_preserves_originals() {
        let path = temp_backup_path("roundtrip");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();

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

        apply_with_backend(&mock, &path, true).unwrap();
        assert!(!mock.get_spi_bool(SPI_GETWINARRANGING).unwrap());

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
        mock.set_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar", 2)
            .unwrap();

        restore_with_backend(&mock, &path).unwrap();
        assert!(!path.exists());
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "EnableSnapBar")
                .unwrap(),
            Some(2)
        );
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
        mock.delete_hkcu_value(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
            .unwrap();

        apply_with_backend(&mock, &path, true).unwrap();
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                .unwrap()
                .as_deref(),
            Some("0")
        );

        apply_with_backend(&mock, &path, true).unwrap();
        let BackupLoad::Loaded(reloaded) = load_saved(&path).unwrap() else {
            panic!("expected loaded backup");
        };
        assert_eq!(reloaded.window_arrangement_active, Some(SavedRegSz::Absent));

        assert!(restore_with_backend(&mock, &path).unwrap());
        assert!(!path.exists());
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                .unwrap(),
            None
        );
    }

    #[test]
    fn crash_during_volatile_passthrough_still_persists_spi_restore() {
        let path = temp_backup_path("volatile_crash");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();

        apply_with_backend(&mock, &path, true).unwrap();
        // Simulate daemon dying while volatile passthrough temporarily flipped
        // in-memory SPI flags back to `true`, leaving persisted HKCU values at "0".
        mock.spi.borrow_mut().insert(SPI_GETWINARRANGING.0, true);
        mock.spi.borrow_mut().insert(SPI_GETDOCKMOVING.0, true);
        mock.spi.borrow_mut().insert(SPI_GETSNAPSIZING.0, true);
        mock.spi_writes.borrow_mut().clear();

        assert!(restore_with_backend(&mock, &path).unwrap());
        assert!(!path.exists());
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, DOCK_MOVING_VALUE)
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, SNAP_SIZING_VALUE)
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            mock.get_hkcu_sz(CONTROL_PANEL_DESKTOP_KEY, WINDOW_ARRANGEMENT_VALUE)
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            *mock.spi_writes.borrow(),
            vec![
                (SPI_SETWINARRANGING.0, true),
                (SPI_SETDOCKMOVING.0, true),
                (SPI_SETSNAPSIZING.0, true),
            ]
        );
    }

    #[test]
    fn restore_ignores_unknown_explorer_advanced_keys_from_backup() {
        let path = temp_backup_path("allowlist");
        let _ = fs::remove_file(&path);
        let mock = MockBackend::new_default_win11();
        mock.set_hkcu_dword(EXPLORER_ADVANCED_KEY, "UnrelatedKey", 0)
            .unwrap();

        let mut crafted = SavedSettings::default();
        crafted
            .explorer_advanced
            .insert("UnrelatedKey".to_string(), Some(99));
        save_atomic(&path, &crafted).unwrap();

        assert!(restore_with_backend(&mock, &path).unwrap());
        assert_eq!(
            mock.get_hkcu_dword(EXPLORER_ADVANCED_KEY, "UnrelatedKey")
                .unwrap(),
            Some(0),
            "unknown keys in backup JSON must never be written to HKCU"
        );
    }

    #[test]
    fn passthrough_flags_respect_user_originally_disabled_spi_flags() {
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
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn corrupt_backup_quarantine_overwrites_existing_corrupt_file_and_io_errors_preserve_backup() {
        let path = temp_backup_path("corrupt_quarantine");
        let corrupt = path.with_extension("json.corrupt");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&corrupt);

        // Pre-populate `.json.corrupt` to prove repeat quarantine succeeds on Windows.
        fs::write(&corrupt, "previous corrupt").unwrap();
        fs::write(&path, "{not-valid-json").unwrap();

        let mock = MockBackend::new_default_win11();
        apply_with_backend(&mock, &path, false).unwrap();
        assert_eq!(fs::read_to_string(&corrupt).unwrap(), "{not-valid-json");

        // A path that fails with an I/O error (directory instead of file) must fail
        // startup instead of discarding or overwriting the backup path.
        let dir_path = temp_backup_path("io_error_dir");
        let _ = fs::remove_dir_all(&dir_path);
        fs::create_dir_all(&dir_path).unwrap();
        assert!(apply_with_backend(&mock, &dir_path, false).is_err());
        assert!(dir_path.is_dir());

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&corrupt);
        let _ = fs::remove_dir_all(&dir_path);
    }
}
