<#
.SYNOPSIS
    One-line remote installer and updater for WindowsWindowSnapping.

.DESCRIPTION
    Run directly from PowerShell on any Windows 10/11 PC to install or update
    in place:
        irm https://raw.githubusercontent.com/NathanJMF/WindowsWindowSnapping/main/installer/web-install.ps1 | iex

    Downloads the latest GitHub Release zip (if published) — zero Rust toolchain
    required — or falls back to cloning and building from source with `git` +
    `cargo`, then invokes `installer/install.ps1` to install or update in place,
    register the elevated logon task + Settings -> Apps entry + Start Menu
    shortcuts, and start `wwsw.exe` immediately.
#>

[CmdletBinding()]
param(
    [string]$Repo = "NathanJMF/WindowsWindowSnapping",
    [string]$Branch = "main",
    [switch]$Standard,
    [switch]$NoStart
)

# Run inside an isolated child scriptblock scope so `irm ... | iex` never
# mutates the caller's interactive session StrictMode or ErrorActionPreference.
& {
    param(
        [string]$RepoName,
        [string]$BranchName,
        [bool]$UseStandard,
        [bool]$SkipStart
    )

    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"

    # Ensure TLS 1.2 is enabled on Windows 10 PowerShell 5.1 hosts where .NET defaults to TLS 1.0.
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }
    catch { }

    $stageDir = Join-Path $env:TEMP ("wws-web-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

    try {
        $releaseZip = Join-Path $stageDir "release.zip"
        $extractDir = Join-Path $stageDir "pkg"
        $releaseInstallPs1 = $null

        # 1. Prefer latest prebuilt GitHub Release (no Rust/Git required on target PC).
        #    Scope try/catch strictly to release discovery, download, and extraction so
        #    installer failures (e.g. UAC cancellation) propagate cleanly instead of
        #    triggering a source build fallback.
        try {
            Write-Host "[wws-web-install] Checking latest release for $RepoName..."
            $headers = @{ "User-Agent" = "WindowsWindowSnapping-Installer" }
            $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$RepoName/releases/latest" -Headers $headers -TimeoutSec 10
            $zipAssets = @($release.assets | Where-Object { $_.name -match '\.zip$' })
            $asset = @($zipAssets | Where-Object { $_.name -match '^WindowsWindowSnapping-.*-win64\.zip$' }) | Select-Object -First 1
            if (-not $asset -and $zipAssets.Count -eq 1) {
                $asset = $zipAssets[0]
            }
            if ($asset) {
                Write-Host "[wws-web-install] Downloading $($asset.name) ($($release.tag_name))..."
                Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $releaseZip -Headers $headers -UseBasicParsing
                Expand-Archive -LiteralPath $releaseZip -DestinationPath $extractDir -Force
                $candidate = Get-ChildItem -LiteralPath $extractDir -Recurse -Filter "install.ps1" | Select-Object -First 1
                if ($candidate) {
                    $releaseInstallPs1 = $candidate.FullName
                }
            }
        }
        catch {
            Write-Host "[wws-web-install] No prebuilt release available yet ($($_.Exception.Message)); falling back to source build..."
        }

        if ($releaseInstallPs1) {
            $argsList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $releaseInstallPs1, "-NoBuild")
            if ($UseStandard) { $argsList += "-Standard" }
            if ($SkipStart) { $argsList += "-NoStart" }
            & powershell.exe @argsList
            if ($LASTEXITCODE -ne 0) {
                throw "install.ps1 exited with code $LASTEXITCODE."
            }
            return
        }

        # 2. Fallback: clone & build from source using git + cargo
        if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
            throw "No prebuilt release found and 'git' is not installed. Install Git + Rust (https://rustup.rs) or publish a GitHub Release."
        }
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            throw "No prebuilt release found and 'cargo' is not installed. Install Rust (https://rustup.rs) or publish a GitHub Release."
        }

        $srcDir = Join-Path $stageDir "src"
        Write-Host "[wws-web-install] Cloning https://github.com/$RepoName.git ($BranchName)..."
        & git clone --depth 1 --branch $BranchName "https://github.com/$RepoName.git" $srcDir
        if ($LASTEXITCODE -ne 0) {
            throw "git clone failed with exit code $LASTEXITCODE."
        }

        $installPs1 = Join-Path $srcDir "installer\install.ps1"
        $argsList = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $installPs1)
        if ($UseStandard) { $argsList += "-Standard" }
        if ($SkipStart) { $argsList += "-NoStart" }
        & powershell.exe @argsList
        if ($LASTEXITCODE -ne 0) {
            throw "install.ps1 exited with code $LASTEXITCODE."
        }
    }
    finally {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
} -RepoName $Repo -BranchName $Branch -UseStandard ([bool]$Standard) -SkipStart ([bool]$NoStart)
