<#
.SYNOPSIS
    One-step uninstaller for WindowsWindowSnapping (wws.exe + wwsw.exe).

.DESCRIPTION
    Cleanly removes WindowsWindowSnapping and restores native Windows snapping:
    1. Auto-elevates via UAC if an elevated scheduled task or elevated wws/wwsw
       process exists (so uninstall never fails with Access Denied — pass
       -NoElevate to suppress auto-elevation in headless tests).
    2. Gracefully stops any running `wwsw` / `wws` process (sending `wws stop`
       so snapped corners & Windows snap settings restore cleanly, with
       `CloseMainWindow` + `Stop-Process -Force` fallback).
    3. Runs `wws.exe restore-settings` so Windows native Snap / SPI / Explorer
       settings are restored cleanly from saved-settings.json.
    4. Removes the logon scheduled task (`WindowsWindowSnapping`), Start Menu
       shortcuts, Windows Settings -> Apps -> Installed Apps entry, and User
       PATH entry.
    5. Removes installed files and cleans up `%LOCALAPPDATA%\WindowsWindowSnapping`
       (including self-deletion when launched from Settings -> Apps).

.EXAMPLE
    .\scripts\uninstall.ps1
    .\scripts\uninstall.ps1 -KeepConfig
#>

[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"),

    [switch]$KeepConfig,

    [switch]$NoElevate,

    [switch]$Quiet,

    [string]$TargetAppData,

    [switch]$PauseOnExit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Normalize InstallDir (handles "%~dp0." passed from uninstall.cmd)
try {
    if (Test-Path -LiteralPath $InstallDir) {
        $InstallDir = (Resolve-Path -LiteralPath $InstallDir).Path.TrimEnd('\')
    }
    else {
        $InstallDir = [System.IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
    }
}
catch {
    $InstallDir = $InstallDir.TrimEnd('\')
}

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Test-NeedsElevationForUninstall {
    # Check if the scheduled task is configured with HighestAvailable RunLevel
    try {
        $xmlText = (& schtasks.exe /Query /TN "WindowsWindowSnapping" /XML 2>$null) -join "`n"
        if ($LASTEXITCODE -eq 0 -and $xmlText -match 'HighestAvailable') {
            return $true
        }
    }
    catch { }

    # Check if a running wwsw/wws process cannot be inspected (UIPI/access denied -> elevated)
    $procs = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
    foreach ($p in $procs) {
        try {
            $null = $p.Handle
        }
        catch {
            return $true
        }
    }
    return $false
}

function Remove-DirectoryFromUserPath {
    param([string]$Directory)
    $norm = $Directory.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $current) { return $false }
    $parts = @($current -split ';' | Where-Object { $_ -and $_.Trim() -ne '' })
    $filtered = @($parts | Where-Object { -not $_.TrimEnd('\').Equals($norm, [System.StringComparison]::OrdinalIgnoreCase) })
    if ($filtered.Count -eq $parts.Count) {
        return $false
    }
    [Environment]::SetEnvironmentVariable("Path", ($filtered -join ';'), "User")
    return $true
}

function Broadcast-EnvironmentChange {
    try {
        Add-Type -Namespace WwsUninstallEnv -Name Native -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Auto)]
public static extern System.IntPtr SendMessageTimeout(
    System.IntPtr hWnd, uint Msg, System.UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out System.UIntPtr lpdwResult);
"@ -ErrorAction SilentlyContinue
        $res = [UIntPtr]::Zero
        $null = [WwsUninstallEnv.Native]::SendMessageTimeout([IntPtr]0xFFFF, 0x001A, [UIntPtr]::Zero, "Environment", 0x0002, 2000, [ref]$res)
    }
    catch { }
}

try {
    # 0. Auto-elevate cleanly via UAC if the installed task or daemon is elevated
    if (-not (Test-IsElevated) -and -not $NoElevate -and (Test-NeedsElevationForUninstall)) {
        Write-Host "[wws-uninstall] Requesting Administrator permission (UAC) to stop the elevated daemon and remove its logon task..."
        $argList = @(
            "-NoProfile",
            "-ExecutionPolicy", "Bypass",
            "-File", "`"$PSCommandPath`"",
            "-InstallDir", "`"$InstallDir`"",
            "-NoElevate",
            "-TargetAppData", "`"$env:APPDATA`""
        )
        if ($KeepConfig) { $argList += "-KeepConfig" }
        if ($Quiet) { $argList += "-Quiet" }
        if ($PauseOnExit) { $argList += "-PauseOnExit" }

        $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList $argList -PassThru -Wait
        exit $proc.ExitCode
    }

    if (-not $TargetAppData) { $TargetAppData = $env:APPDATA }

    $installedExe = Join-Path $InstallDir "wws.exe"
    $installedGuiExe = Join-Path $InstallDir "wwsw.exe"
    $installedUninstallPs1 = Join-Path $InstallDir "uninstall.ps1"
    $installedUninstallCmd = Join-Path $InstallDir "uninstall.cmd"

    # 1. Gracefully stop any running wwsw/wws process
    $running = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
    if ($running.Count -gt 0) {
        Write-Host "[wws-uninstall] Gracefully stopping running wws/wwsw process(es)..."
        if (Test-Path -LiteralPath $installedExe) {
            try {
                $null = & $installedExe stop 2>$null
            }
            catch {
                # Ignore if older CLI build does not implement `stop`.
            }
        }

        foreach ($p in $running) {
            try {
                if (-not $p.HasExited) {
                    $null = $p.CloseMainWindow()
                }
            }
            catch {
                # Process may have already exited.
            }
        }

        $deadline = (Get-Date).AddMilliseconds(2000)
        while ((Get-Date) -lt $deadline) {
            if (@(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue).Count -eq 0) {
                break
            }
            Start-Sleep -Milliseconds 150
        }

        $stillRunning = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
        if ($stillRunning.Count -gt 0) {
            Write-Host "[wws-uninstall] Force-stopping remaining wws/wwsw process(es)..."
            $stillRunning | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 350
        }
    }

    # 2. Restore Windows snap settings and unregister logon task via wws.exe if present
    if (Test-Path -LiteralPath $installedExe) {
        Write-Host "[wws-uninstall] Restoring original Windows snap settings..."
        & $installedExe restore-settings
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "wws.exe restore-settings exited with code $LASTEXITCODE."
        }

        Write-Host "[wws-uninstall] Removing logon task via wws.exe uninstall..."
        & $installedExe uninstall
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "wws.exe uninstall exited with code $LASTEXITCODE."
        }
    }
    else {
        Write-Host "[wws-uninstall] Binary not found at $installedExe; checking scheduled tasks directly..."
    }

    # 3. Ensure no residual scheduled task remains
    $taskNames = @("WindowsWindowSnapping", "WindowsWindowSnapping-Elevated")
    foreach ($tn in $taskNames) {
        $null = & schtasks.exe /Query /TN $tn 2>$null
        if ($LASTEXITCODE -eq 0) {
            Write-Host "[wws-uninstall] Deleting residual scheduled task '$tn'..."
            & schtasks.exe /Delete /TN $tn /F
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Could not delete scheduled task '$tn' (may require an Administrator PowerShell prompt)."
            }
        }
    }

    # 4. Remove Start Menu shortcuts
    $startMenuDir = Join-Path $TargetAppData "Microsoft\Windows\Start Menu\Programs\Windows Window Snapping"
    if (Test-Path -LiteralPath $startMenuDir) {
        Remove-Item -LiteralPath $startMenuDir -Recurse -Force -ErrorAction SilentlyContinue
        Write-Host "[wws-uninstall] Removed Start Menu shortcuts."
    }

    # 5. Remove Windows Settings -> Apps -> Installed Apps entry
    $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
    if (Test-Path -LiteralPath $uninstallRegPath) {
        Remove-Item -LiteralPath $uninstallRegPath -Force -ErrorAction SilentlyContinue
        Write-Host "[wws-uninstall] Removed Windows Settings -> Apps entry."
    }

    # 6. Remove InstallDir from User PATH
    if (Remove-DirectoryFromUserPath -Directory $InstallDir) {
        Broadcast-EnvironmentChange
        Write-Host "[wws-uninstall] Removed $InstallDir from User PATH."
    }

    # 7. Remove binaries and installed uninstaller scripts
    foreach ($binPath in @($installedGuiExe, $installedExe)) {
        if (Test-Path -LiteralPath $binPath) {
            Remove-Item -LiteralPath $binPath -Force
            Write-Host "[wws-uninstall] Removed $binPath"
        }
    }

    $runningFromInstallDir = $false
    try {
        $selfDir = (Split-Path -Path $PSCommandPath -Parent).TrimEnd('\')
        $runningFromInstallDir = $selfDir.Equals($InstallDir, [System.StringComparison]::OrdinalIgnoreCase)
    }
    catch { }

    if (-not $runningFromInstallDir) {
        foreach ($helper in @($installedUninstallCmd, $installedUninstallPs1)) {
            if (Test-Path -LiteralPath $helper) {
                Remove-Item -LiteralPath $helper -Force -ErrorAction SilentlyContinue
            }
        }
        if (-not $KeepConfig -and (Test-Path -LiteralPath $InstallDir)) {
            $remaining = @(Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue)
            if ($remaining.Count -eq 0) {
                Remove-Item -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue
                Write-Host "[wws-uninstall] Removed empty directory $InstallDir"
            }
            else {
                Write-Host "[wws-uninstall] Directory $InstallDir still contains files ($($remaining.Name -join ', ')); leaving intact."
            }
        }
    }
    else {
        # Launched from inside InstallDir (e.g. Windows Settings -> Apps -> Uninstall):
        # schedule a tiny deferred cleanup after this script exits.
        $escapedDir = $InstallDir.Replace('"', '""')
        if ($KeepConfig) {
            $cleanupCmd = "ping -n 3 127.0.0.1 >nul & del /f /q `"$escapedDir\uninstall.cmd`" `"$escapedDir\uninstall.ps1`" >nul 2>&1"
        }
        else {
            $cleanupCmd = "ping -n 3 127.0.0.1 >nul & del /f /q `"$escapedDir\uninstall.cmd`" `"$escapedDir\uninstall.ps1`" >nul 2>&1 & rmdir `"$escapedDir`" >nul 2>&1"
        }
        Start-Process -FilePath "cmd.exe" -ArgumentList "/c $cleanupCmd" -WindowStyle Hidden
        Write-Host "[wws-uninstall] Scheduled self-cleanup of $InstallDir."
    }

    Write-Host ""
    Write-Host "[wws-uninstall] Uninstall complete. Native Windows snapping has been restored." -ForegroundColor Green
}
finally {
    if ($PauseOnExit -and -not $Quiet) {
        Write-Host ""
        Write-Host "Press any key to close..."
        try { $null = $Host.UI.RawUI.ReadKey("NoEcho,IncludeKeyDown") } catch { Start-Sleep -Seconds 3 }
    }
}
