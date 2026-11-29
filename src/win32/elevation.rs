//! Process elevation detection and Task Scheduler logon task management.
//!
//! Uses documented Win32 security token APIs (`OpenProcessToken` +
//! `GetTokenInformation(TokenElevation)`) and `schtasks.exe` so `wws` can
//! optionally launch elevated at user logon without UAC prompts, enabling
//! snapping of Task Manager and Administrator terminals.

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Scheduled Task name managed by `wws install` / `wws uninstall`.
pub const LOGON_TASK_NAME: &str = "WindowsWindowSnapping";

/// Win32 `CREATE_NO_WINDOW` process creation flag to prevent console flash.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0 .0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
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

/// Returns `true` if the current process is running with an elevated
/// (Administrator) security token.
pub fn is_elevated() -> bool {
    let mut token_raw = HANDLE::default();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) };
    if ok.is_err() {
        return false;
    }
    let token = OwnedHandle(token_raw);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_len: u32 = 0;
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
}

/// Returns `true` if the `WindowsWindowSnapping` logon task is currently
/// registered in Task Scheduler.
pub fn is_logon_task_installed() -> bool {
    Command::new("schtasks.exe")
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
pub(crate) fn build_logon_task_xml(exe_path: &Path, elevated: bool, user_id: Option<&str>) -> String {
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

/// Installs (or updates) a Task Scheduler logon task that launches
/// `<exe_path> run` at user logon.
///
/// When `elevated` is `true`, configures `RunLevel = HighestAvailable` so
/// snapping works on elevated windows (Task Manager, Admin terminals) without
/// UAC prompts at logon. Creating an elevated task requires an elevated shell.
pub fn install_logon_task(exe_path: &Path, elevated: bool) -> Result<(), String> {
    if elevated && !is_elevated() {
        return Err(
            "installing an elevated logon task requires an Administrator terminal".to_string(),
        );
    }

    let canonical = fs::canonicalize(exe_path).unwrap_or_else(|_| exe_path.to_path_buf());
    // Strip extended-length `\\?\` prefix if canonicalize added it, as Task Scheduler
    // expects standard Win32 paths.
    let clean_path = strip_verbatim_prefix(&canonical);

    let user_id = current_user_id();
    let xml = build_logon_task_xml(&clean_path, elevated, user_id.as_deref());
    let xml_bytes = encode_utf16le_with_bom(&xml);

    let temp_path = std::env::temp_dir().join(format!(
        "wws-logon-task-{}.xml",
        std::process::id()
    ));
    fs::write(&temp_path, &xml_bytes)
        .map_err(|e| format!("failed to write temporary task XML: {e}"))?;
    let _temp_guard = TempFileGuard(temp_path.clone());

    let output = Command::new("schtasks.exe")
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

    let output = Command::new("schtasks.exe")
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
        assert!(xml_elevated.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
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
}
