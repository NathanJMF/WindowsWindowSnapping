//! Process elevation detection and Task Scheduler logon task management.
//!
//! Uses documented Win32 security token APIs (`OpenProcessToken` +
//! `GetTokenInformation(TokenElevation)`) and `schtasks.exe` so `wws` can
//! optionally launch elevated at user logon without UAC prompts, enabling
//! snapping of Task Manager and Administrator terminals.

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, GetTokenInformation, TokenElevation,
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
};

use crate::win32::{to_wide_null, OwnedHandle};

/// Scheduled Task name managed by `wws install` / `wws uninstall`.
pub const LOGON_TASK_NAME: &str = "WindowsWindowSnapping";

/// Win32 `CREATE_NO_WINDOW` process creation flag to prevent console flash.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` attribute bit (symlinks, junctions, mount points).
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Win32 standard ACE types.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;
const SYSTEM_AUDIT_ACE_TYPE: u8 = 2;
const SYSTEM_ALARM_ACE_TYPE: u8 = 3;
const ACCESS_DENIED_OBJECT_ACE_TYPE: u8 = 6;
const SYSTEM_AUDIT_OBJECT_ACE_TYPE: u8 = 7;
const SYSTEM_ALARM_OBJECT_ACE_TYPE: u8 = 8;
const ACCESS_DENIED_CALLBACK_ACE_TYPE: u8 = 10;
const ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE: u8 = 12;
const SYSTEM_AUDIT_CALLBACK_ACE_TYPE: u8 = 13;
const SYSTEM_ALARM_CALLBACK_ACE_TYPE: u8 = 14;
const SYSTEM_AUDIT_CALLBACK_OBJECT_ACE_TYPE: u8 = 15;
const SYSTEM_ALARM_CALLBACK_OBJECT_ACE_TYPE: u8 = 16;
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 17;
const SYSTEM_RESOURCE_ATTRIBUTE_ACE_TYPE: u8 = 18;
const SYSTEM_SCOPED_POLICY_ID_ACE_TYPE: u8 = 19;

/// Win32 `INHERIT_ONLY_ACE` flag (applies only to newly created children, not the object itself).
const INHERIT_ONLY_ACE: u8 = 0x08;

/// Access mask bits that allow modifying, replacing, deleting children, or taking ownership:
/// `FILE_WRITE_DATA (0x0002)` | `FILE_APPEND_DATA (0x0004)` | `FILE_WRITE_EA (0x0010)` |
/// `FILE_DELETE_CHILD (0x0040)` | `FILE_WRITE_ATTRIBUTES (0x0100)` | `DELETE (0x0001_0000)` |
/// `WRITE_DAC (0x0004_0000)` | `WRITE_OWNER (0x0008_0000)` | `GENERIC_WRITE (0x4000_0000)` |
/// `GENERIC_ALL (0x1000_0000)`.
const WRITE_OR_MODIFY_ACCESS_MASK: u32 = 0x0002
    | 0x0004
    | 0x0010
    | 0x0040
    | 0x0100
    | 0x0001_0000
    | 0x0004_0000
    | 0x0008_0000
    | 0x4000_0000
    | 0x1000_0000;

/// Trusted system/administrator SIDs permitted to own or write elevated install directories/binaries.
const TRUSTED_ADMIN_SIDS: &[&str] = &[
    "S-1-5-18",                                                       // NT AUTHORITY\SYSTEM
    "S-1-5-32-544",                                                   // BUILTIN\Administrators
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464", // NT SERVICE\TrustedInstaller
];

struct OwnedLocalMem(HLOCAL);

impl Drop for OwnedLocalMem {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: `self.0` was allocated by a Win32 API that requires `LocalFree`.
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

struct OwnedCoTaskMem(*const c_void);

impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` and must be
            // released via `CoTaskMemFree`.
            unsafe {
                CoTaskMemFree(Some(self.0));
            }
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Resolves `%SystemRoot%\System32\<exe_name>` via `GetSystemDirectoryW` so
/// elevated callers never rely on `CreateProcessW`'s CWD search order.
fn system32_exe(exe_name: &str) -> Result<PathBuf, String> {
    let mut buf = vec![0u16; 260];
    // SAFETY: `buf` is a writable UTF-16 buffer of length `buf.len()`.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 {
        return Err(format!(
            "GetSystemDirectoryW failed while locating {exe_name}"
        ));
    }
    if len >= buf.len() {
        buf.resize(len + 1, 0);
        // SAFETY: `buf` has been resized to fit the full system directory path plus NUL.
        let len2 = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
        if len2 == 0 || len2 >= buf.len() {
            return Err(format!("GetSystemDirectoryW retry failed for {exe_name}"));
        }
        buf.truncate(len2);
    } else {
        buf.truncate(len);
    }
    let dir = PathBuf::from(String::from_utf16_lossy(&buf));
    Ok(dir.join(exe_name))
}

fn known_folder_path(folder_id: &windows::core::GUID) -> Option<PathBuf> {
    // SAFETY: `SHGetKnownFolderPath` allocates a NUL-terminated UTF-16 string
    // using COM task memory, freed immediately by `OwnedCoTaskMem`.
    let raw: PWSTR = unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) }.ok()?;
    let _guard = OwnedCoTaskMem(raw.0.cast::<c_void>());
    // SAFETY: `raw` is a valid NUL-terminated UTF-16 string allocated by `SHGetKnownFolderPath`.
    let s = unsafe { raw.to_string() }.ok()?;
    if s.is_empty() {
        return None;
    }
    let path = PathBuf::from(s);
    Some(
        fs::canonicalize(&path)
            .map(|c| strip_verbatim_prefix(&c))
            .unwrap_or(path),
    )
}

/// Returns `true` if the current process is running with an elevated
/// (Administrator) security token. Cached for the lifetime of the process.
pub fn is_elevated() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let mut token_raw = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` returns the valid pseudo-handle and
        // `token_raw` is valid stack storage receiving an owned token handle.
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) };
        if ok.is_err() {
            return false;
        }
        let token = OwnedHandle(token_raw);

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned_len: u32 = 0;
        // SAFETY: `token.0` is an open queryable token handle and `elevation` is
        // sized to `size_of::<TOKEN_ELEVATION>()`.
        let res = unsafe {
            GetTokenInformation(
                token.0,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned_len,
            )
        };
        res.is_ok() && elevation.TokenIsElevated != 0
    })
}

/// Returns `true` if the `WindowsWindowSnapping` logon task is currently
/// registered in Task Scheduler.
pub fn is_logon_task_installed() -> bool {
    let Ok(schtasks) = system32_exe("schtasks.exe") else {
        return false;
    };
    Command::new(schtasks)
        .args(["/Query", "/TN", LOGON_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Builds a Task Scheduler 1.2 XML definition for running `exe_path run` at
/// interactive user logon with battery and unlimited-runtime settings suited
/// for a desktop background utility.
pub(crate) fn build_logon_task_xml(
    exe_path: &Path,
    elevated: bool,
    user_id: Option<&str>,
) -> String {
    let run_level = if elevated {
        "HighestAvailable"
    } else {
        "LeastPrivilege"
    };
    let escaped_exe = xml_escape(&exe_path.to_string_lossy());
    let trigger_user = match user_id {
        Some(u) if !u.is_empty() => format!("\n      <UserId>{}</UserId>", xml_escape(u)),
        _ => String::new(),
    };
    let principal_user = match user_id {
        Some(u) if !u.is_empty() => format!("\n      <UserId>{}</UserId>", xml_escape(u)),
        _ => String::new(),
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Ubuntu-style keyboard and mouse window snapping for Windows</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>{trigger_user}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">{principal_user}
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>{run_level}</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{escaped_exe}</Command>
      <Arguments>run</Arguments>
    </Exec>
  </Actions>
</Task>
"#
    )
}

fn current_user_id() -> Option<String> {
    let user = std::env::var("USERNAME").ok()?;
    if user.is_empty() {
        return None;
    }
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => Some(format!("{domain}\\{user}")),
        _ => Some(user),
    }
}

fn encode_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + s.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn program_files_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::with_capacity(2);
    for folder_id in [&FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86] {
        if let Some(root) = known_folder_path(folder_id) {
            if !roots
                .iter()
                .any(|existing| path_components_eq(existing, &root))
            {
                roots.push(root);
            }
        }
    }
    roots
}

/// Returns `true` if `path` is located inside an administrator-protected
/// `Program Files` directory resolved via `SHGetKnownFolderPath`
/// (`FOLDERID_ProgramFiles` / `FOLDERID_ProgramFilesX86`).
pub fn is_admin_protected_install_path(path: &Path) -> bool {
    let roots = program_files_roots();
    is_path_under_any_root(path, &roots)
}

/// Validates that `path` (and every directory from `path` up through the
/// matched `Program Files` root) lives under `Program Files`, contains no NTFS
/// reparse points (symlinks/junctions), is owned by a trusted system/admin
/// principal (`SYSTEM`, `Administrators`, or `TrustedInstaller`), and has a
/// restrictive DACL that grants write/modify/delete-child access ONLY to those
/// trusted system/admin principals.
pub fn is_admin_write_protected_path(path: &Path) -> Result<(), String> {
    let roots = program_files_roots();
    let matched_root = find_matching_root(path, &roots)
        .ok_or_else(|| format!("path '{}' is outside Program Files", path.display()))?;
    reject_reparse_points_in_ancestry(path)?;

    // Walk every path component from `path` up to and including `matched_root`.
    let mut cur = path.to_path_buf();
    loop {
        verify_dacl_and_owner_admin_only(&cur)?;
        if path_components_eq(&cur, &matched_root) {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
    Ok(())
}

fn reject_reparse_points_in_ancestry(path: &Path) -> Result<(), String> {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp);
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let meta = fs::symlink_metadata(&cur)
            .map_err(|e| format!("failed to inspect metadata for '{}': {e}", cur.display()))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(format!(
                "path component '{}' is a reparse point (symlink/junction)",
                cur.display()
            ));
        }
    }
    Ok(())
}

fn sid_to_string(sid: PSID) -> Result<String, String> {
    if sid.0.is_null() {
        return Err("null SID".to_string());
    }
    let mut wide_ptr = PWSTR::null();
    // SAFETY: `sid` is non-null and points into a valid security descriptor/ACE;
    // `ConvertSidToStringSidW` allocates `wide_ptr` via `LocalAlloc`, freed by `OwnedLocalMem`.
    unsafe { ConvertSidToStringSidW(sid, &mut wide_ptr) }
        .map_err(|e| format!("ConvertSidToStringSidW failed: {e}"))?;
    let _mem = OwnedLocalMem(HLOCAL(wide_ptr.0.cast::<c_void>()));
    // SAFETY: `wide_ptr` is a valid NUL-terminated UTF-16 string owned until `_mem` drops.
    let s =
        unsafe { wide_ptr.to_string() }.map_err(|e| format!("invalid UTF-16 SID string: {e}"))?;
    Ok(s)
}

fn is_trusted_admin_sid(sid_str: &str) -> bool {
    TRUSTED_ADMIN_SIDS
        .iter()
        .any(|trusted| trusted.eq_ignore_ascii_case(sid_str))
}

fn is_non_granting_ace_type(ace_type: u8) -> bool {
    matches!(
        ace_type,
        ACCESS_DENIED_ACE_TYPE
            | SYSTEM_AUDIT_ACE_TYPE
            | SYSTEM_ALARM_ACE_TYPE
            | ACCESS_DENIED_OBJECT_ACE_TYPE
            | SYSTEM_AUDIT_OBJECT_ACE_TYPE
            | SYSTEM_ALARM_OBJECT_ACE_TYPE
            | ACCESS_DENIED_CALLBACK_ACE_TYPE
            | ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE
            | SYSTEM_AUDIT_CALLBACK_ACE_TYPE
            | SYSTEM_ALARM_CALLBACK_ACE_TYPE
            | SYSTEM_AUDIT_CALLBACK_OBJECT_ACE_TYPE
            | SYSTEM_ALARM_CALLBACK_OBJECT_ACE_TYPE
            | SYSTEM_MANDATORY_LABEL_ACE_TYPE
            | SYSTEM_RESOURCE_ATTRIBUTE_ACE_TYPE
            | SYSTEM_SCOPED_POLICY_ID_ACE_TYPE
    )
}

fn verify_dacl_and_owner_admin_only(path: &Path) -> Result<(), String> {
    let wide = to_wide_null(&path.to_string_lossy());

    let mut owner_sid = PSID::default();
    let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide` is NUL-terminated UTF-16 and all out pointers refer to valid stack
    // locals; `sd` is freed by `_sd_guard`, and `owner_sid`/`dacl_ptr` borrow from `sd`.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner_sid),
            None,
            Some(&mut dacl_ptr),
            None,
            &mut sd,
        )
    };
    let _sd_guard = OwnedLocalMem(HLOCAL(sd.0));

    if status != ERROR_SUCCESS {
        return Err(format!(
            "GetNamedSecurityInfoW failed for '{}' (error {})",
            path.display(),
            status.0
        ));
    }

    let owner_str = sid_to_string(owner_sid)
        .map_err(|e| format!("failed to read owner SID for '{}': {e}", path.display()))?;
    if !is_trusted_admin_sid(&owner_str) {
        return Err(format!(
            "'{}' is owned by untrusted principal {owner_str}",
            path.display()
        ));
    }

    if dacl_ptr.is_null() {
        return Err(format!(
            "'{}' has a null DACL (unrestricted write access)",
            path.display()
        ));
    }

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl_ptr` is a valid ACL inside `sd`, and `size_info` matches `AclSizeInformation`.
    unsafe {
        GetAclInformation(
            dacl_ptr,
            (&mut size_info as *mut ACL_SIZE_INFORMATION).cast::<c_void>(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(|e| format!("GetAclInformation failed for '{}': {e}", path.display()))?;

    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount` and `dacl_ptr` remains valid while `_sd_guard` lives.
        if unsafe { GetAce(dacl_ptr, idx, &mut ace_ptr) }.is_err() || ace_ptr.is_null() {
            return Err(format!(
                "failed to inspect ACE #{idx} on '{}'",
                path.display()
            ));
        }
        // SAFETY: Every ACE returned by `GetAce` starts with an `ACE_HEADER` within `sd`.
        let header = unsafe { &*(ace_ptr.cast::<ACE_HEADER>()) };
        if (header.AceFlags & INHERIT_ONLY_ACE) != 0 {
            continue;
        }
        if is_non_granting_ace_type(header.AceType) {
            continue;
        }
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            // Fail closed on object/callback/compound/unknown allow ACE types rather
            // than silently skipping an unrecognized write grant.
            return Err(format!(
                "'{}' contains unsupported granting ACE type {} (fail-closed)",
                path.display(),
                header.AceType
            ));
        }
        // SAFETY: `header.AceType == ACCESS_ALLOWED_ACE_TYPE` guarantees the ACE
        // layout matches `ACCESS_ALLOWED_ACE` with its SID beginning at `SidStart`.
        let allow_ace = unsafe { &*(ace_ptr.cast::<ACCESS_ALLOWED_ACE>()) };
        if (allow_ace.Mask & WRITE_OR_MODIFY_ACCESS_MASK) == 0 {
            continue;
        }
        let ace_sid = PSID(
            (&allow_ace.SidStart as *const u32)
                .cast::<c_void>()
                .cast_mut(),
        );
        let ace_sid_str = sid_to_string(ace_sid).map_err(|e| {
            format!(
                "failed to decode write ACE SID on '{}': {e}",
                path.display()
            )
        })?;
        if !is_trusted_admin_sid(&ace_sid_str) {
            return Err(format!(
                "'{}' grants write/modify/delete-child access to untrusted principal {ace_sid_str}",
                path.display()
            ));
        }
    }

    Ok(())
}

fn path_components_lower(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect()
}

fn path_components_eq(a: &Path, b: &Path) -> bool {
    path_components_lower(a) == path_components_lower(b)
}

fn find_matching_root(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let path_parts = path_components_lower(path);
    if path_parts.is_empty() {
        return None;
    }
    roots.iter().find_map(|root| {
        let root_parts = path_components_lower(root);
        if !root_parts.is_empty()
            && path_parts.len() > root_parts.len()
            && path_parts[..root_parts.len()] == root_parts[..]
        {
            Some(root.clone())
        } else {
            None
        }
    })
}

fn is_path_under_any_root(path: &Path, roots: &[PathBuf]) -> bool {
    find_matching_root(path, roots).is_some()
}

/// Installs (or updates) a Task Scheduler logon task that launches
/// `<exe_path> run` at user logon.
///
/// When `elevated` is `true`, configures `RunLevel = HighestAvailable` so
/// snapping works on elevated windows (Task Manager, Admin terminals) without
/// UAC prompts at logon. Creating an elevated task requires an elevated shell
/// and an executable stored in an administrator-write-protected `Program Files`
/// directory (verified for absence of reparse points and non-admin write ACEs).
pub fn install_logon_task(exe_path: &Path, elevated: bool) -> Result<(), String> {
    if elevated && !is_elevated() {
        return Err(
            "installing an elevated logon task requires an Administrator terminal".to_string(),
        );
    }

    let clean_path = if elevated {
        let canonical = fs::canonicalize(exe_path).map_err(|e| {
            format!(
                "failed to resolve executable path {} for elevated logon task: {e}",
                exe_path.display()
            )
        })?;
        let cleaned = strip_verbatim_prefix(&canonical);
        is_admin_write_protected_path(&cleaned).map_err(|reason| {
            format!(
                "refusing to register an elevated (HighestAvailable) logon task for '{}': {reason}. Install into %ProgramFiles%\\WindowsWindowSnapping (via Install.vbs) or omit --elevated for a standard per-user task.",
                cleaned.display()
            )
        })?;
        cleaned
    } else {
        let canonical = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
        strip_verbatim_prefix(&canonical)
    };

    let user_id = current_user_id();
    let xml = build_logon_task_xml(&clean_path, elevated, user_id.as_deref());
    let xml_bytes = encode_utf16le_with_bom(&xml);

    // For elevated tasks, stage the temporary XML inside the verified
    // admin-write-protected directory alongside `clean_path` (with `create_new`
    // so symlinks/pre-planted files cannot hijack it) rather than user-writable %TEMP%.
    let xml_dir = if elevated {
        clean_path
            .parent()
            .ok_or_else(|| "cannot determine parent directory for elevated task XML".to_string())?
            .to_path_buf()
    } else {
        std::env::temp_dir()
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path = xml_dir.join(format!(
        "wws-logon-task-{}-{}.xml",
        std::process::id(),
        nonce
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|e| format!("failed to create temporary task XML: {e}"))?;
    let _temp_guard = TempFileGuard(temp_path.clone());
    file.write_all(&xml_bytes)
        .map_err(|e| format!("failed to write temporary task XML: {e}"))?;
    drop(file);

    let schtasks = system32_exe("schtasks.exe")?;
    let output = Command::new(schtasks)
        .args([
            "/Create",
            "/TN",
            LOGON_TASK_NAME,
            "/XML",
            &temp_path.to_string_lossy(),
            "/F",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to execute schtasks.exe: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!("schtasks /Create failed: {detail}"))
    }
}

/// Removes the `WindowsWindowSnapping` Task Scheduler logon task if present.
pub fn uninstall_logon_task() -> Result<(), String> {
    if !is_logon_task_installed() {
        return Ok(());
    }

    let schtasks = system32_exe("schtasks.exe")?;
    let output = Command::new(schtasks)
        .args(["/Delete", "/TN", LOGON_TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to execute schtasks.exe: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!("schtasks /Delete failed: {detail}"))
    }
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escapes_special_chars_and_sets_run_level() {
        let xml_elevated = build_logon_task_xml(
            Path::new(r"C:\Program Files\A & B\wws.exe"),
            true,
            Some(r"PC\User"),
        );
        assert!(xml_elevated.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml_elevated.contains(r"<Command>C:\Program Files\A &amp; B\wws.exe</Command>"));
        assert!(xml_elevated.contains("<Arguments>run</Arguments>"));
        assert!(
            xml_elevated.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>")
        );
        assert!(xml_elevated.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));

        let xml_standard = build_logon_task_xml(Path::new(r"C:\wws.exe"), false, None);
        assert!(xml_standard.contains("<RunLevel>LeastPrivilege</RunLevel>"));
    }

    #[test]
    fn strip_verbatim_prefix_handles_standard_and_unc() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\C:\Tools\wws.exe")),
            PathBuf::from(r"C:\Tools\wws.exe")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\wws.exe")),
            PathBuf::from(r"\\server\share\wws.exe")
        );
    }

    #[test]
    fn admin_protected_path_check_matches_program_files_only() {
        let roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];
        assert!(is_path_under_any_root(
            Path::new(r"C:\Program Files\WindowsWindowSnapping\wwsw.exe"),
            &roots
        ));
        assert!(is_path_under_any_root(
            Path::new(r"c:\program files\windowswindowsnapping\wws.exe"),
            &roots
        ));
        assert!(!is_path_under_any_root(
            Path::new(r"C:\Program FilesEvil\WindowsWindowSnapping\wwsw.exe"),
            &roots
        ));
        assert!(!is_path_under_any_root(
            Path::new(r"C:\Users\Alice\AppData\Local\WindowsWindowSnapping\wwsw.exe"),
            &roots
        ));
        assert!(!is_path_under_any_root(
            Path::new(r"C:\Program Files"),
            &roots
        ));
    }

    #[test]
    fn dacl_verification_rejects_user_temp_and_accepts_system_protected_dir() {
        let temp_dir = std::env::temp_dir();
        assert!(
            verify_dacl_and_owner_admin_only(&temp_dir).is_err(),
            "user TEMP directory must be rejected as user-writable/user-owned"
        );
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            let pf_path = PathBuf::from(pf);
            if pf_path.exists() {
                assert!(
                    verify_dacl_and_owner_admin_only(&pf_path).is_ok(),
                    "standard Program Files directory should pass DACL+owner write-protection check"
                );
            }
        }
    }
}
