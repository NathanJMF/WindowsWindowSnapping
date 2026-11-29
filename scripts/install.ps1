<#
.SYNOPSIS
    One-step installer for WindowsWindowSnapping (wws.exe + wwsw.exe).

.DESCRIPTION
    Makes installing or updating WindowsWindowSnapping effortless:
    1. Builds `wws.exe` and `wwsw.exe` in release mode (as the current user,
       before UAC elevation) only when binaries are missing or source files
       are newer — or uses -NoBuild / -ForceBuild / -BinaryPath.
    2. Self-elevates via a single Windows UAC prompt by default so the logon
       task runs with RunLevel=Highest (enabling snapping of elevated apps like
       Task Manager and Admin terminals without UAC prompts at sign-in). Pass
       -Standard to install without elevation.
    3. Gracefully stops any running `wwsw`/`wws` instance, copies `wws.exe`,
       `wwsw.exe`, `uninstall.ps1`, and `uninstall.cmd` into
       `%LOCALAPPDATA%\WindowsWindowSnapping`.
    4. Registers:
       - Task Scheduler logon task (`WindowsWindowSnapping` -> `wwsw.exe run`)
       - Windows Settings -> Apps -> Installed Apps entry (one-click uninstall)
       - Start Menu shortcuts (`Windows Window Snapping` + `Uninstall`)
       - User PATH entry (so `wws status` / `wws stop` work in any terminal)
    5. Starts zero-console `wwsw.exe` immediately (unless -NoStart is passed).

.EXAMPLE
    .\scripts\install.ps1
    .\scripts\install.ps1 -Standard
    .\scripts\install.ps1 -NoBuild -NoStart
#>

[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"),

    [string]$BinaryPath,

    [switch]$NoBuild,

    [switch]$ForceBuild,

    # Kept for backwards compatibility; elevated install is now the default.
    [switch]$Elevated,

    # Install as a standard (non-elevated) user without UAC elevation.
    [switch]$Standard,

    [switch]$NoAutoStart,

    # Kept for backwards compatibility; starting immediately is now the default.
    [switch]$StartNow,

    [switch]$NoStart,

    [switch]$NoPath,

    [switch]$NoShortcuts,

    [switch]$NoAppsEntry,

    # Kept for backwards compatibility; SPI_SETWINARRANGING=0 is already default.
    [switch]$FullDisableSnap,

    # Internal: prevents recursive elevation attempts and disables UAC prompt in headless tests.
    [switch]$NoElevate,

    # Internal: original user's LOCALAPPDATA/APPDATA/SID when elevated under a different admin account.
    [string]$TargetLocalAppData,
    [string]$TargetAppData,

    # Internal: pause at end when invoked via double-clicked install.cmd.
    [switch]$PauseOnExit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$useElevated = (-not $Standard) -or $Elevated
$shouldStart = (-not $NoStart) -or $StartNow

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Test-NeedsCargoBuild {
    param([string]$Root)
    $cli = Join-Path $Root "target\release\wws.exe"
    $gui = Join-Path $Root "target\release\wwsw.exe"
    if (-not (Test-Path -LiteralPath $cli) -or -not (Test-Path -LiteralPath $gui)) {
        return $true
    }
    $oldestBin = [Math]::Min((Get-Item -LiteralPath $cli).LastWriteTimeUtc.Ticks, (Get-Item -LiteralPath $gui).LastWriteTimeUtc.Ticks)
    $watchFiles = @(
        (Join-Path $Root "Cargo.toml"),
        (Join-Path $Root "Cargo.lock"),
        (Join-Path $Root ".cargo\config.toml")
    ) | Where-Object { Test-Path -LiteralPath $_ }
    foreach ($f in $watchFiles) {
        if ((Get-Item -LiteralPath $f).LastWriteTimeUtc.Ticks -gt $oldestBin) {
            return $true
        }
    }
    $srcDir = Join-Path $Root "src"
    if (Test-Path -LiteralPath $srcDir) {
        $newestSrc = Get-ChildItem -LiteralPath $srcDir -Recurse -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTimeUtc -Descending |
            Select-Object -First 1
        if ($newestSrc -and $newestSrc.LastWriteTimeUtc.Ticks -gt $oldestBin) {
            return $true
        }
    }
    return $false
}

function Get-CrateVersion {
    param([string]$Root)
    $versionFile = Join-Path $Root "VERSION"
    if (Test-Path -LiteralPath $versionFile) {
        $v = (Get-Content -LiteralPath $versionFile -Raw).Trim()
        if ($v) { return $v }
    }
    $cargoToml = Join-Path $Root "Cargo.toml"
    if (Test-Path -LiteralPath $cargoToml) {
        $match = Select-String -LiteralPath $cargoToml -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
        if ($match) {
            return $match.Matches[0].Groups[1].Value
        }
    }
    return "0.1.0"
}

function Add-DirectoryToUserPath {
    param([string]$Directory)
    $norm = $Directory.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = @()
    if ($current) {
        $parts = @($current -split ';' | Where-Object { $_ -and $_.Trim() -ne '' })
    }
    foreach ($p in $parts) {
        if ($p.TrimEnd('\').Equals($norm, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $false
        }
    }
    $updated = (@($parts) + $norm) -join ';'
    [Environment]::SetEnvironmentVariable("Path", $updated, "User")
    return $true
}

function Broadcast-EnvironmentChange {
    try {
        Add-Type -Namespace WwsInstallEnv -Name Native -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true, CharSet = System.Runtime.InteropServices.CharSet.Auto)]
public static extern System.IntPtr SendMessageTimeout(
    System.IntPtr hWnd, uint Msg, System.UIntPtr wParam, string lParam,
    uint fuFlags, uint uTimeout, out System.UIntPtr lpdwResult);
"@ -ErrorAction SilentlyContinue
        $res = [UIntPtr]::Zero
        $null = [WwsInstallEnv.Native]::SendMessageTimeout([IntPtr]0xFFFF, 0x001A, [UIntPtr]::Zero, "Environment", 0x0002, 2000, [ref]$res)
    }
    catch {
        # Best-effort broadcast so new terminals see PATH immediately.
    }
}

function New-Shortcut {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$Arguments = "",
        [string]$WorkingDirectory = "",
        [string]$Description = "",
        [int]$WindowStyle = 1
    )
    $shell = New-Object -ComObject WScript.Shell
    $sc = $shell.CreateShortcut($ShortcutPath)
    $sc.TargetPath = $TargetPath
    if ($Arguments) { $sc.Arguments = $Arguments }
    if ($WorkingDirectory) { $sc.WorkingDirectory = $WorkingDirectory }
    if ($Description) { $sc.Description = $Description }
    $sc.WindowStyle = $WindowStyle
    $sc.Save()
}

function Write-SelfContainedUninstallCmd {
    param([string]$TargetDir)
    $cmdPath = Join-Path $TargetDir "uninstall.cmd"
    $content = @"
@echo off
setlocal
set "INSTALL_DIR=%~dp0"
if "%INSTALL_DIR:~-1%"=="\" set "INSTALL_DIR=%INSTALL_DIR:~0,-1%"
cd /d "%TEMP%"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%INSTALL_DIR%\uninstall.ps1" -InstallDir "%INSTALL_DIR%" %*
set "EXIT_CODE=%ERRORLEVEL%"
if not "%EXIT_CODE%"=="0" (
    echo.
    echo Uninstall exited with code %EXIT_CODE%.
    pause
)
exit /b %EXIT_CODE%
"@
    Set-Content -LiteralPath $cmdPath -Value $content -Encoding ASCII
    return $cmdPath
}

try {
    # 1. Build release binaries as the normal user BEFORE any UAC elevation
    #    so cargo/rustup use the user's own toolchain and target/ stays user-owned.
    if (-not $BinaryPath) {
        $hasCargoToml = Test-Path -LiteralPath (Join-Path $repoRoot "Cargo.toml")
        if (-not $NoBuild -and $hasCargoToml) {
            if ($ForceBuild -or (Test-NeedsCargoBuild -Root $repoRoot)) {
                Write-Host "[wws-install] Building release binaries (wws.exe + wwsw.exe)..."
                Push-Location $repoRoot
                try {
                    & cargo build --release
                    if ($LASTEXITCODE -ne 0) {
                        throw "cargo build --release failed with exit code $LASTEXITCODE."
                    }
                }
                finally {
                    Pop-Location
                }
            }
            else {
                Write-Host "[wws-install] Release binaries are already up to date (skipping cargo build)."
            }
        }
        $BinaryPath = Join-Path $repoRoot "target\release\wws.exe"
        if (-not (Test-Path -LiteralPath $BinaryPath)) {
            $prebuilt = Join-Path $repoRoot "wws.exe"
            if (Test-Path -LiteralPath $prebuilt) {
                $BinaryPath = $prebuilt
            }
        }
    }

    $resolvedBinary = (Resolve-Path -LiteralPath $BinaryPath -ErrorAction Stop).Path

    # 2. Self-elevate via UAC when elevated install is requested and we are not yet admin.
    if ($useElevated -and -not (Test-IsElevated)) {
        if ($NoElevate) {
            throw "Elevated install requires an Administrator PowerShell prompt (re-run as Admin or pass -Standard)."
        }

        Write-Host "[wws-install] Requesting Administrator permission (UAC) to register the elevated logon task..."
        $argList = @(
            "-NoProfile",
            "-ExecutionPolicy", "Bypass",
            "-File", "`"$PSCommandPath`"",
            "-InstallDir", "`"$InstallDir`"",
            "-BinaryPath", "`"$resolvedBinary`"",
            "-NoBuild",
            "-Elevated",
            "-NoElevate",
            "-TargetLocalAppData", "`"$env:LOCALAPPDATA`"",
            "-TargetAppData", "`"$env:APPDATA`""
        )
        if ($NoAutoStart) { $argList += "-NoAutoStart" }
        if ($NoStart) { $argList += "-NoStart" }
        if ($NoPath) { $argList += "-NoPath" }
        if ($NoShortcuts) { $argList += "-NoShortcuts" }
        if ($NoAppsEntry) { $argList += "-NoAppsEntry" }
        if ($FullDisableSnap) { $argList += "-FullDisableSnap" }
        if ($PauseOnExit) { $argList += "-PauseOnExit" }

        $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList $argList -PassThru -Wait
        if ($proc.ExitCode -ne 0) {
            throw "Elevated installation exited with code $($proc.ExitCode)."
        }
        exit 0
    }

    if (-not $TargetLocalAppData) { $TargetLocalAppData = $env:LOCALAPPDATA }
    if (-not $TargetAppData) { $TargetAppData = $env:APPDATA }

    $sourceDir = Split-Path -Path $resolvedBinary -Parent
    $sourceGuiBinary = Join-Path $sourceDir "wwsw.exe"
    $hasGuiBinary = Test-Path -LiteralPath $sourceGuiBinary
    Write-Host "[wws-install] Source CLI binary : $resolvedBinary"
    if ($hasGuiBinary) {
        Write-Host "[wws-install] Source GUI binary : $sourceGuiBinary"
    }

    $installedExe = Join-Path $InstallDir "wws.exe"
    $installedGuiExe = Join-Path $InstallDir "wwsw.exe"

    # 3. Gracefully stop any currently running wwsw/wws instance before replacing binaries
    $running = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
    if ($running.Count -gt 0) {
        Write-Host "[wws-install] Gracefully stopping running wws/wwsw process(es)..."
        $stopCli = if (Test-Path -LiteralPath $installedExe) { $installedExe } else { $resolvedBinary }
        try {
            $null = & $stopCli stop 2>$null
        }
        catch {
            # Ignore if older CLI build does not implement `stop`.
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
            Write-Host "[wws-install] Force-stopping remaining wws/wwsw process(es)..."
            $stillRunning | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 400
        }
    }

    # 4. Copy binaries and self-contained uninstaller into InstallDir
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -LiteralPath $resolvedBinary -Destination $installedExe -Force
    Write-Host "[wws-install] Installed CLI binary to : $installedExe"

    if ($hasGuiBinary) {
        Copy-Item -LiteralPath $sourceGuiBinary -Destination $installedGuiExe -Force
        Write-Host "[wws-install] Installed GUI binary to : $installedGuiExe"
    }

    $sourceUninstallPs1 = Join-Path $PSScriptRoot "uninstall.ps1"
    $installedUninstallPs1 = Join-Path $InstallDir "uninstall.ps1"
    if (Test-Path -LiteralPath $sourceUninstallPs1) {
        Copy-Item -LiteralPath $sourceUninstallPs1 -Destination $installedUninstallPs1 -Force
    }
    $installedUninstallCmd = Write-SelfContainedUninstallCmd -TargetDir $InstallDir
    Write-Host "[wws-install] Installed uninstaller to: $installedUninstallCmd"

    # 5. Register logon scheduled task (unless -NoAutoStart)
    $taskRegistered = $false
    $taskName = "WindowsWindowSnapping"
    if (-not $NoAutoStart) {
        $installArgs = @("install")
        if ($useElevated) {
            $installArgs += "--elevated"
        }

        $modeLabel = if ($useElevated) { "elevated" } else { "standard" }
        Write-Host "[wws-install] Registering logon task ($modeLabel)..."
        & $installedExe @installArgs
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "wws.exe install returned exit code $LASTEXITCODE; falling back to schtasks.exe registration."
            $taskExe = if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe }
            $runArgs = "run"
            if ($FullDisableSnap) {
                $runArgs += " --full-disable-snap"
            }
            $tr = "`"$taskExe`" $runArgs"
            $rl = if ($useElevated) { "HIGHEST" } else { "LIMITED" }
            & schtasks.exe /Create /TN $taskName /TR $tr /SC ONLOGON /RL $rl /F
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to register scheduled task '$taskName' (exit code $LASTEXITCODE)."
            }
        }
        $taskRegistered = $true
    }

    # 6. Register Windows Settings -> Apps -> Installed Apps entry (per-user HKCU)
    if (-not $NoAppsEntry) {
        $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
        $version = Get-CrateVersion -Root $repoRoot
        $totalBytes = (Get-ChildItem -LiteralPath $InstallDir -File -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum
        $estimatedKB = [int][Math]::Max(1, [Math]::Ceiling(($totalBytes) / 1024.0))

        New-Item -Path $uninstallRegPath -Force | Out-Null
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayName" -Value "Windows Window Snapping"
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayVersion" -Value $version
        Set-ItemProperty -Path $uninstallRegPath -Name "Publisher" -Value "NathanJMF"
        Set-ItemProperty -Path $uninstallRegPath -Name "InstallLocation" -Value $InstallDir
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayIcon" -Value (if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe })
        Set-ItemProperty -Path $uninstallRegPath -Name "UninstallString" -Value "`"$installedUninstallCmd`""
        Set-ItemProperty -Path $uninstallRegPath -Name "QuietUninstallString" -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$installedUninstallPs1`" -InstallDir `"$InstallDir`" -Quiet"
        Set-ItemProperty -Path $uninstallRegPath -Name "URLInfoAbout" -Value "https://github.com/NathanJMF/WindowsWindowSnapping"
        Set-ItemProperty -Path $uninstallRegPath -Name "NoModify" -Value 1 -Type DWord
        Set-ItemProperty -Path $uninstallRegPath -Name "NoRepair" -Value 1 -Type DWord
        Set-ItemProperty -Path $uninstallRegPath -Name "EstimatedSize" -Value $estimatedKB -Type DWord
        Write-Host "[wws-install] Registered in Windows Settings -> Apps -> Installed Apps."
    }

    # 7. Create Start Menu shortcuts
    if (-not $NoShortcuts) {
        $startMenuDir = Join-Path $TargetAppData "Microsoft\Windows\Start Menu\Programs\Windows Window Snapping"
        New-Item -ItemType Directory -Force -Path $startMenuDir | Out-Null
        $launchTarget = if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe }
        New-Shortcut `
            -ShortcutPath (Join-Path $startMenuDir "Windows Window Snapping.lnk") `
            -TargetPath $launchTarget `
            -Arguments "run" `
            -WorkingDirectory $InstallDir `
            -Description "Start Windows Window Snapping" `
            -WindowStyle 7
        New-Shortcut `
            -ShortcutPath (Join-Path $startMenuDir "Uninstall Windows Window Snapping.lnk") `
            -TargetPath $installedUninstallCmd `
            -WorkingDirectory $InstallDir `
            -Description "Uninstall Windows Window Snapping and restore native Windows snapping"
        Write-Host "[wws-install] Added Start Menu shortcuts in: $startMenuDir"
    }

    # 8. Add InstallDir to User PATH so `wws status` / `wws stop` work anywhere
    if (-not $NoPath) {
        if (Add-DirectoryToUserPath -Directory $InstallDir) {
            Broadcast-EnvironmentChange
            Write-Host "[wws-install] Added $InstallDir to your User PATH."
        }
    }

    # 9. Launch zero-console wwsw.exe right away (unless -NoStart)
    if ($shouldStart) {
        if ($taskRegistered) {
            Write-Host "[wws-install] Starting via scheduled task '$taskName'..."
            & schtasks.exe /Run /TN $taskName | Out-Null
            if ($LASTEXITCODE -ne 0) {
                throw "Failed to start scheduled task '$taskName' (exit code $LASTEXITCODE)."
            }
        }
        else {
            $launchExe = if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe }
            $runArgs = @("run")
            if ($FullDisableSnap) {
                $runArgs += "--full-disable-snap"
            }
            Write-Host "[wws-install] Starting $launchExe $($runArgs -join ' ') ..."
            Start-Process -FilePath $launchExe -ArgumentList $runArgs -WindowStyle Hidden
        }
        Start-Sleep -Milliseconds 600
    }

    Write-Host ""
    Write-Host "[wws-install] Installation complete!" -ForegroundColor Green
    Write-Host "  Installed to : $InstallDir"
    Write-Host "  Check status : wws status"
    Write-Host "  Stop daemon  : wws stop"
    Write-Host "  Uninstall    : Settings -> Apps -> Windows Window Snapping, Start Menu, or uninstall.cmd"
}
finally {
    if ($PauseOnExit) {
        Write-Host ""
        Write-Host "Press any key to close..."
        try { $null = $Host.UI.RawUI.ReadKey("NoEcho,IncludeKeyDown") } catch { Start-Sleep -Seconds 3 }
    }
}
