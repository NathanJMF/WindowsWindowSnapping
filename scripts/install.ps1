<#
.SYNOPSIS
    Builds and installs WindowsWindowSnapping (wws.exe) for the current user.

.DESCRIPTION
    Builds `wws` in release mode (unless -NoBuild or -BinaryPath is provided),
    installs `wws.exe` into `%LOCALAPPDATA%\WindowsWindowSnapping` (or custom
    -InstallDir), and optionally registers a logon scheduled task (standard or
    elevated with -Elevated so snapping works on elevated/admin windows without
    UAC prompts at sign-in).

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

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

if ($Elevated -and -not (Test-IsElevated)) {
    throw "Installing an elevated logon task (-Elevated) requires an Administrator PowerShell prompt. Re-run PowerShell as Administrator or omit -Elevated."
}

# 1. Build release binary unless skipped or explicitly supplied
if (-not $BinaryPath) {
    if (-not $NoBuild) {
        Write-Host "[wws-install] Building release binary with cargo..."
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
Write-Host "[wws-install] Source binary: $resolvedBinary"

# 2. Stop any currently running wws instance cleanly before replacing the binary
$running = Get-Process -Name "wws" -ErrorAction SilentlyContinue
if ($running) {
    Write-Host "[wws-install] Stopping running wws process(es)..."
    $running | Stop-Process -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 400
}

# 3. Copy wws.exe to InstallDir
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$installedExe = Join-Path $InstallDir "wws.exe"
Copy-Item -LiteralPath $resolvedBinary -Destination $installedExe -Force
Write-Host "[wws-install] Installed binary to: $installedExe"

# 4. Register logon scheduled task (unless -NoAutoStart)
if (-not $NoAutoStart) {
    $installArgs = @("install")
    if ($Elevated) {
        $installArgs += "--elevated"
    }

    Write-Host "[wws-install] Registering logon task via: wws.exe $($installArgs -join ' ')"
    & $installedExe @installArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "wws.exe install returned exit code $LASTEXITCODE; falling back to schtasks.exe registration."
        $taskName = "WindowsWindowSnapping"
        $runArgs = "run"
        if ($FullDisableSnap) {
            $runArgs += " --full-disable-snap"
        }
        $tr = "`"$installedExe`" $runArgs"
        $rl = if ($Elevated) { "HIGHEST" } else { "LIMITED" }
        & schtasks.exe /Create /TN $taskName /TR $tr /SC ONLOGON /RL $rl /F
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to register scheduled task '$taskName' (exit code $LASTEXITCODE)."
        }
    }
}

# 5. Optionally launch right away
if ($StartNow) {
    $runArgs = @("run")
    if ($FullDisableSnap) {
        $runArgs += "--full-disable-snap"
    }
    Write-Host "[wws-install] Starting $installedExe $($runArgs -join ' ') ..."
    Start-Process -FilePath $installedExe -ArgumentList $runArgs -WindowStyle Hidden
}

Write-Host "[wws-install] Done! Installed at: $installedExe"
Write-Host "  Check status : `"$installedExe`" status"
Write-Host "  Run manually : `"$installedExe`" run"
Write-Host "  Uninstall    : .\scripts\uninstall.ps1"
