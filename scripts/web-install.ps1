<#
.SYNOPSIS
    One-line remote installer for WindowsWindowSnapping.

.DESCRIPTION
    Run directly from PowerShell on any Windows 10/11 PC:
        irm https://raw.githubusercontent.com/NathanJMF/WindowsWindowSnapping/main/scripts/web-install.ps1 | iex

    Downloads the latest GitHub Release zip (if published) — zero Rust toolchain
    required — or falls back to cloning and building from source with `git` +
    `cargo`, then invokes `scripts/install.ps1` to install, register the
    elevated logon task + Settings -> Apps entry + Start Menu shortcuts, and
    start `wwsw.exe` immediately.
#>

[CmdletBinding()]
param(
    [string]$Repo = "NathanJMF/WindowsWindowSnapping",
    [string]$Branch = "main",
    [switch]$Standard,
    [switch]$NoStart
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$stageDir = Join-Path $env:TEMP ("wws-web-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

try {
    $installedFromRelease = $false
    $releaseZip = Join-Path $stageDir "release.zip"
    $extractDir = Join-Path $stageDir "pkg"

    # 1. Prefer latest prebuilt GitHub Release (no Rust/Git required on target PC)
    try {
        Write-Host "[wws-web-install] Checking latest release for $Repo..."
        $headers = @{ "User-Agent" = "WindowsWindowSnapping-Installer" }
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers -TimeoutSec 10
        $asset = @($release.assets | Where-Object { $_.name -match '\.zip$' }) | Select-Object -First 1
        if ($asset) {
            Write-Host "[wws-web-install] Downloading $($asset.name) ($($release.tag_name))..."
            Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $releaseZip -Headers $headers -UseBasicParsing
            Expand-Archive -LiteralPath $releaseZip -DestinationPath $extractDir -Force
            $installPs1 = Get-ChildItem -LiteralPath $extractDir -Recurse -Filter "install.ps1" | Select-Object -First 1
            if ($installPs1) {
                $argsList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installPs1.FullName, "-NoBuild")
                if ($Standard) { $argsList += "-Standard" }
                if ($NoStart) { $argsList += "-NoStart" }
                & powershell.exe @argsList
                if ($LASTEXITCODE -ne 0) {
                    throw "install.ps1 exited with code $LASTEXITCODE."
                }
                $installedFromRelease = $true
            }
        }
    }
    catch {
        Write-Host "[wws-web-install] No prebuilt release available yet ($($_.Exception.Message)); falling back to source build..."
    }

    # 2. Fallback: clone & build from source using git + cargo
    if (-not $installedFromRelease) {
        if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
            throw "No prebuilt release found and 'git' is not installed. Install Git + Rust (https://rustup.rs) or publish a GitHub Release."
        }
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            throw "No prebuilt release found and 'cargo' is not installed. Install Rust (https://rustup.rs) or publish a GitHub Release."
        }

        $srcDir = Join-Path $stageDir "src"
        Write-Host "[wws-web-install] Cloning https://github.com/$Repo.git ($Branch)..."
        & git clone --depth 1 --branch $Branch "https://github.com/$Repo.git" $srcDir
        if ($LASTEXITCODE -ne 0) {
            throw "git clone failed with exit code $LASTEXITCODE."
        }

        $installPs1 = Join-Path $srcDir "scripts\install.ps1"
        $argsList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installPs1)
        if ($Standard) { $argsList += "-Standard" }
        if ($NoStart) { $argsList += "-NoStart" }
        & powershell.exe @argsList
        if ($LASTEXITCODE -ne 0) {
            throw "install.ps1 exited with code $LASTEXITCODE."
        }
    }
}
finally {
    Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
}
