<#
.SYNOPSIS
    Packages a standalone WindowsWindowSnapping release archive (.zip) with zero runtime dependencies.
#>

[CmdletBinding()]
param(
    [string]$Version,
    [string]$OutDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot "..")).Path "dist"),
    [switch]$NoBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $Version) {
    $m = Select-String -LiteralPath (Join-Path $repoRoot "Cargo.toml") -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
    $Version = if ($m) { $m.Matches[0].Groups[1].Value } else { "0.1.0" }
}

if (-not $NoBuild) {
    Push-Location $repoRoot
    try {
        & cargo build --release --locked
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release --locked failed" }
    }
    finally { Pop-Location }
}

$stage = Join-Path $env:TEMP ("wws-pkg-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $stage, (Join-Path $stage "installer"), $OutDir | Out-Null
try {
    Copy-Item (Join-Path $repoRoot "target\release\wws.exe") $stage
    Copy-Item (Join-Path $repoRoot "target\release\wwsw.exe") $stage
    Copy-Item (Join-Path $repoRoot "Install.vbs"), (Join-Path $repoRoot "Uninstall.vbs"), (Join-Path $repoRoot "README.md"), (Join-Path $repoRoot "RULES.md"), (Join-Path $repoRoot "LICENSE") $stage
    Copy-Item (Join-Path $repoRoot "installer\install.ps1"), (Join-Path $repoRoot "installer\uninstall.ps1"), (Join-Path $repoRoot "installer\installer-ui.ps1"), (Join-Path $repoRoot "installer\install.cmd"), (Join-Path $repoRoot "installer\uninstall.cmd") (Join-Path $stage "installer")
    Set-Content -LiteralPath (Join-Path $stage "VERSION") -Value $Version -Encoding ASCII

    $zipPath = Join-Path $OutDir "WindowsWindowSnapping-v$Version-win64.zip"
    if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath -Force }
    Compress-Archive -Path "$stage\*" -DestinationPath $zipPath -Force
    Write-Host "[wws-package] Created release archive: $zipPath"
}
finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
