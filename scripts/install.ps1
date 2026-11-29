<#
.SYNOPSIS
    Builds and installs WindowsWindowSnapping (wws.exe + zero-console wwsw.exe) for the current user.

.DESCRIPTION
    Builds `wws` and `wwsw` in release mode (unless -NoBuild or -BinaryPath is
    provided), gracefully stops any running `wwsw`/`wws` instances, installs both
    `wws.exe` (CLI) and `wwsw.exe` (zero-console GUI subsystem background daemon)
    into `%LOCALAPPDATA%\WindowsWindowSnapping` (or custom -InstallDir), and
    registers a logon scheduled task (standard or elevated with -Elevated so
    snapping works on elevated/admin windows without UAC prompts at sign-in).

.EXAMPLE
    .\scripts\install.ps1
    .\scripts\install.ps1 -Elevated -StartNow
#>

[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"),

    [string]$BinaryPath,

    [switch]$NoBuild,

    [switch]$Elevated,

    [switch]$NoAutoStart,

    [switch]$FullDisableSnap,

    [switch]$StartNow
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$taskName = "WindowsWindowSnapping"

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Stop-WwsGracefully {
    param([string]$CliExe)

    $procs = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
    if ($procs.Count -eq 0) {
        return
    }

    Write-Host "[wws-install] Gracefully stopping running wws/wwsw process(es)..."
    if ($CliExe -and (Test-Path -LiteralPath $CliExe)) {
        try {
            $null = & $CliExe stop 2>$null
        }
        catch {
            # Ignore if older CLI build does not implement `stop`.
        }
    }

    foreach ($p in $procs) {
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
        $alive = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
        if ($alive.Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 150
    }

    $stillAlive = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue)
    if ($stillAlive.Count -gt 0) {
        Write-Host "[wws-install] Force-stopping remaining wws/wwsw process(es)..."
        $stillAlive | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 300
    }
}

if ($Elevated -and -not (Test-IsElevated)) {
    throw "Installing an elevated logon task (-Elevated) requires an Administrator PowerShell prompt. Re-run PowerShell as Administrator or omit -Elevated."
}

# 1. Build release binaries (wws.exe + wwsw.exe) unless skipped or explicitly supplied
if (-not $BinaryPath) {
    if (-not $NoBuild) {
        Write-Host "[wws-install] Building release binaries (wws + wwsw) with cargo..."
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
    $BinaryPath = Join-Path $repoRoot "target\release\wws.exe"
}

$resolvedBinary = (Resolve-Path -LiteralPath $BinaryPath -ErrorAction Stop).Path
$sourceDir = Split-Path -Parent $resolvedBinary
$sourceGuiBinary = Join-Path $sourceDir "wwsw.exe"
Write-Host "[wws-install] Source CLI binary: $resolvedBinary"
if (Test-Path -LiteralPath $sourceGuiBinary) {
    Write-Host "[wws-install] Source GUI binary: $sourceGuiBinary"
}

# 2. Gracefully stop any running wwsw/wws instance before replacing binaries
$installedExe = Join-Path $InstallDir "wws.exe"
$installedGuiExe = Join-Path $InstallDir "wwsw.exe"
Stop-WwsGracefully -CliExe $installedExe

# 3. Copy wws.exe and wwsw.exe (if present) to InstallDir
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Copy-Item -LiteralPath $resolvedBinary -Destination $installedExe -Force
Write-Host "[wws-install] Installed CLI binary to: $installedExe"

$hasGuiExe = $false
if (Test-Path -LiteralPath $sourceGuiBinary) {
    Copy-Item -LiteralPath $sourceGuiBinary -Destination $installedGuiExe -Force
    Write-Host "[wws-install] Installed GUI binary to: $installedGuiExe"
    $hasGuiExe = $true
}

# 4. Register logon scheduled task (unless -NoAutoStart)
$taskRegistered = $false
if (-not $NoAutoStart) {
    $installArgs = @("install")
    if ($Elevated) {
        $installArgs += "--elevated"
    }

    Write-Host "[wws-install] Registering logon task via: wws.exe $($installArgs -join ' ')"
    & $installedExe @installArgs
    if ($LASTEXITCODE -eq 0) {
        $taskRegistered = $true
    }
    else {
        Write-Warning "wws.exe install returned exit code $LASTEXITCODE; falling back to schtasks.exe registration."
        $daemonExe = if ($hasGuiExe) { $installedGuiExe } else { $installedExe }
        $runArgs = "run"
        if ($FullDisableSnap) {
            $runArgs += " --full-disable-snap"
        }
        $tr = "`"$daemonExe`" $runArgs"
        $rl = if ($Elevated) { "HIGHEST" } else { "LIMITED" }
        & schtasks.exe /Create /TN $taskName /TR $tr /SC ONLOGON /RL $rl /F
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to register scheduled task '$taskName' (exit code $LASTEXITCODE)."
        }
        $taskRegistered = $true
    }
}

# 5. Optionally launch right away (via Task Scheduler when registered so it starts detached & elevated with zero console window)
if ($StartNow) {
    if ($taskRegistered) {
        Write-Host "[wws-install] Starting scheduled task '$taskName'..."
        & schtasks.exe /Run /TN $taskName
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "schtasks /Run failed (exit $LASTEXITCODE); launching daemon binary directly."
            $launchExe = if ($hasGuiExe) { $installedGuiExe } else { $installedExe }
            $runArgs = @("run")
            if ($FullDisableSnap) { $runArgs += "--full-disable-snap" }
            Start-Process -FilePath $launchExe -ArgumentList $runArgs -WindowStyle Hidden
        }
    }
    else {
        $launchExe = if ($hasGuiExe) { $installedGuiExe } else { $installedExe }
        $runArgs = @("run")
        if ($FullDisableSnap) {
            $runArgs += "--full-disable-snap"
        }
        Write-Host "[wws-install] Starting $launchExe $($runArgs -join ' ') ..."
        Start-Process -FilePath $launchExe -ArgumentList $runArgs -WindowStyle Hidden
    }
}

Write-Host "[wws-install] Done! Installed at: $InstallDir"
Write-Host "  Check status : `"$installedExe`" status"
Write-Host "  Stop daemon  : `"$installedExe`" stop"
Write-Host "  Uninstall    : .\scripts\uninstall.ps1"
