<#
.SYNOPSIS
    Uninstalls WindowsWindowSnapping (wws.exe + wwsw.exe), restores native Windows snap settings, and removes its logon task.

.DESCRIPTION
    1. Gracefully stops any running `wwsw` / `wws` process (sending `wws stop`
       and `CloseMainWindow` first so snapped corners & Windows snap settings
       restore cleanly, with `Stop-Process -Force` fallback).
    2. Runs `wws.exe restore-settings` so Windows native Snap / SPI / Explorer
       settings are restored cleanly from saved-settings.json.
    3. Runs `wws.exe uninstall` (and cleans up any residual WindowsWindowSnapping
       scheduled task via schtasks.exe if still present).
    4. Removes `wws.exe`, `wwsw.exe`, and (unless -KeepConfig is passed) the
       install directory if empty.

.EXAMPLE
    .\scripts\uninstall.ps1
    .\scripts\uninstall.ps1 -KeepConfig
#>

[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"),

    [switch]$KeepConfig
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$installedExe = Join-Path $InstallDir "wws.exe"
$installedGuiExe = Join-Path $InstallDir "wwsw.exe"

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

    $deadline = (Get-Date).AddMilliseconds(1800)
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
        Start-Sleep -Milliseconds 300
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
            Write-Warning "Could not delete scheduled task '$tn' (may require an elevated PowerShell prompt)."
        }
    }
}

# 4. Remove binaries (and install directory unless -KeepConfig)
foreach ($binPath in @($installedGuiExe, $installedExe)) {
    if (Test-Path -LiteralPath $binPath) {
        Remove-Item -LiteralPath $binPath -Force
        Write-Host "[wws-uninstall] Removed $binPath"
    }
}

if (-not $KeepConfig -and (Test-Path -LiteralPath $InstallDir)) {
    $remaining = @(Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue)
    if ($remaining.Count -eq 0) {
        Remove-Item -LiteralPath $InstallDir -Force
        Write-Host "[wws-uninstall] Removed empty directory $InstallDir"
    }
    else {
        Write-Host "[wws-uninstall] Directory $InstallDir still contains files ($($remaining.Name -join ', ')); leaving intact. Remove manually if unwanted."
    }
}

Write-Host "[wws-uninstall] Uninstall complete."
