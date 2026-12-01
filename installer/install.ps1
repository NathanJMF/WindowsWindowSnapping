<#
.SYNOPSIS
    One-step installer and updater for WindowsWindowSnapping (wws.exe + wwsw.exe).

.DESCRIPTION
    Makes installing or updating WindowsWindowSnapping in place effortless:
    1. Builds `wws.exe` and `wwsw.exe` in release mode (as the current user,
       before UAC elevation) only when binaries are missing or source files
       are newer — or uses -NoBuild / -ForceBuild / -BinaryPath.
    2. Self-elevates via a single Windows UAC prompt by default so the logon
       task runs with RunLevel=Highest (enabling snapping of elevated apps like
       Task Manager and Admin terminals without UAC prompts at sign-in). Pass
       -Standard to install without elevation.
    3. Installs elevated binaries and self-contained uninstaller into
       `%ProgramFiles%\WindowsWindowSnapping` (verified admin-write-protected,
       no reparse points, no non-admin write ACEs) — or into
       `%LOCALAPPDATA%\WindowsWindowSnapping` for `-Standard` installs — while
       keeping per-user crash backups in `%LOCALAPPDATA%\WindowsWindowSnapping`.
    4. Gracefully stops any running `wwsw`/`wws` instance via `WM_CLOSE`,
       stages backups of previous binaries, replaces binaries with retry, and
       retains rollback backups and legacy files until task registration and
       verified daemon startup succeed.
    5. Registers:
       - Task Scheduler logon task (`WindowsWindowSnapping` -> `wwsw.exe run`)
       - Windows Settings -> Apps -> Installed Apps entry (one-click uninstall)
       - Start Menu shortcuts (`Windows Window Snapping` + `Uninstall`)
       - User PATH entry preserving `REG_EXPAND_SZ` (`%VAR%` entries intact)
    6. Starts zero-console `wwsw.exe` immediately and verifies it stays running
       (unless -NoStart is passed).

.EXAMPLE
    .\installer\install.ps1
    .\installer\install.ps1 -Standard
    .\installer\install.ps1 -NoBuild -NoStart
#>

[CmdletBinding()]
param(
    [string]$InstallDir = "",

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

    # Internal: SID of the interactive user who launched UAC elevation (guards against separate-admin UAC mismatch).
    [string]$InitiatingUserSid = "",

    # Internal: optional named pipe for streaming structured progress updates to installer/installer-ui.ps1.
    [string]$ProgressPipe = "",

    # Internal: pause at end when invoked via double-clicked installer/install.cmd.
    [switch]$PauseOnExit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$useElevated = (-not $Standard) -or $Elevated
$shouldStart = (-not $NoStart) -or $StartNow
$currentSessionId = (Get-Process -Id $PID).SessionId

$script:ProgressPipeClient = $null
$script:ProgressPipeWriter = $null
if ($ProgressPipe -and $ProgressPipe -match '^wws-progress-[0-9a-f]{32}$') {
    try {
        Add-Type -AssemblyName System.Core -ErrorAction SilentlyContinue
        $pipeClient = New-Object System.IO.Pipes.NamedPipeClientStream(".", $ProgressPipe, [System.IO.Pipes.PipeDirection]::Out)
        $pipeClient.Connect(1500)
        $pipeWriter = New-Object System.IO.StreamWriter($pipeClient, [System.Text.Encoding]::UTF8)
        $pipeWriter.AutoFlush = $true
        $script:ProgressPipeClient = $pipeClient
        $script:ProgressPipeWriter = $pipeWriter
    }
    catch {
        $script:ProgressPipeClient = $null
        $script:ProgressPipeWriter = $null
    }
}

function Send-InstallProgress {
    param(
        [int]$Percent,
        [string]$Status,
        [string]$Detail = ""
    )
    if ($script:ProgressPipeWriter) {
        try {
            $safeStatus = ($Status -replace '[\r\n|]+', ' ').Trim()
            $safeDetail = ($Detail -replace '[\r\n]+', ' ').Trim()
            $script:ProgressPipeWriter.WriteLine("STEP|$Percent|$safeStatus|$safeDetail")
        }
        catch { }
    }
}

function Close-InstallProgressPipe {
    if ($script:ProgressPipeWriter) {
        try { $script:ProgressPipeWriter.Dispose() } catch { }
        $script:ProgressPipeWriter = $null
    }
    if ($script:ProgressPipeClient) {
        try { $script:ProgressPipeClient.Dispose() } catch { }
        $script:ProgressPipeClient = $null
    }
}

function Get-CurrentUserSid {
    return [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
}

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Normalize-DirectoryPath {
    param([string]$PathValue)
    try {
        if (Test-Path -LiteralPath $PathValue) {
            return (Resolve-Path -LiteralPath $PathValue).Path.TrimEnd('\')
        }
        return [System.IO.Path]::GetFullPath($PathValue).TrimEnd('\')
    }
    catch {
        return $PathValue.TrimEnd('\')
    }
}

function Test-PathHasReparsePoint {
    param([string]$PathValue)
    $cur = $PathValue.TrimEnd('\')
    while ($cur -and $cur.Length -gt 3) {
        if (Test-Path -LiteralPath $cur) {
            try {
                $item = Get-Item -LiteralPath $cur -Force -ErrorAction Stop
                if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                    return $true
                }
            }
            catch {
                return $true
            }
        }
        $parent = Split-Path -Path $cur -Parent
        if (-not $parent -or $parent -eq $cur) { break }
        $cur = $parent.TrimEnd('\')
    }
    return $false
}

function Test-IsTrustedAdminSid {
    param([string]$SidString)
    if (-not $SidString) { return $false }
    $trusted = @(
        "S-1-5-18",     # NT AUTHORITY\SYSTEM
        "S-1-5-32-544", # BUILTIN\Administrators
        "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464" # NT SERVICE\TrustedInstaller
    )
    foreach ($t in $trusted) {
        if ($SidString.Equals($t, [System.StringComparison]::OrdinalIgnoreCase)) {
            return $true
        }
    }
    return $false
}

function Test-AclAndOwnerAdminOnly {
    param([string]$PathValue)
    if (-not $PathValue -or -not (Test-Path -LiteralPath $PathValue)) {
        return $false
    }

    try {
        $acl = Get-Acl -LiteralPath $PathValue -ErrorAction Stop
    }
    catch {
        return $false
    }

    # 1. Verify trusted Owner (an untrusted owner implicitly holds WRITE_DAC).
    try {
        $ownerSid = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
        if (-not (Test-IsTrustedAdminSid -SidString $ownerSid)) {
            return $false
        }
    }
    catch {
        return $false
    }

    # 2. Fail closed on null/empty DACL.
    $rules = @($acl.Access)
    if ($rules.Count -eq 0) {
        return $false
    }

    # Include explicit + raw GENERIC_WRITE (0x40000000) and GENERIC_ALL (0x10000000).
    $writeMask = (
        [int][System.Security.AccessControl.FileSystemRights]::WriteData -bor
        [int][System.Security.AccessControl.FileSystemRights]::AppendData -bor
        [int][System.Security.AccessControl.FileSystemRights]::WriteExtendedAttributes -bor
        [int][System.Security.AccessControl.FileSystemRights]::WriteAttributes -bor
        [int][System.Security.AccessControl.FileSystemRights]::Delete -bor
        [int][System.Security.AccessControl.FileSystemRights]::DeleteSubdirectoriesAndFiles -bor
        [int][System.Security.AccessControl.FileSystemRights]::ChangePermissions -bor
        [int][System.Security.AccessControl.FileSystemRights]::TakeOwnership -bor
        0x40000000 -bor
        0x10000000
    )

    foreach ($rule in $rules) {
        if ($rule.AccessControlType -ne [System.Security.AccessControl.AccessControlType]::Allow) {
            continue
        }
        if (($rule.PropagationFlags -band [System.Security.AccessControl.PropagationFlags]::InheritOnly) -ne 0) {
            continue
        }
        if (([int]$rule.FileSystemRights -band $writeMask) -eq 0) {
            continue
        }
        $sidStr = ""
        try {
            $sidStr = $rule.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value
        }
        catch {
            $sidStr = $rule.IdentityReference.Value
        }
        if (-not (Test-IsTrustedAdminSid -SidString $sidStr)) {
            return $false
        }
    }
    return $true
}

function Test-IsAdminProtectedPath {
    param([string]$PathValue)
    if (-not $PathValue) { return $false }
    if (Test-PathHasReparsePoint -PathValue $PathValue) { return $false }

    $norm = Normalize-DirectoryPath -PathValue $PathValue
    $roots = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramW6432) |
        Where-Object { $_ -and $_.Trim() -ne '' } |
        ForEach-Object { Normalize-DirectoryPath -PathValue $_ } |
        Select-Object -Unique
    $matchedRoot = $null
    foreach ($root in $roots) {
        if ($norm.StartsWith(($root + "\"), [System.StringComparison]::OrdinalIgnoreCase)) {
            $matchedRoot = $root
            break
        }
    }
    if (-not $matchedRoot) {
        return $false
    }

    # Walk every existing path component from leaf up to and including $matchedRoot.
    $cur = $norm
    while ($cur) {
        if (Test-Path -LiteralPath $cur) {
            if (-not (Test-AclAndOwnerAdminOnly -PathValue $cur)) {
                return $false
            }
        }
        if ($cur.Equals($matchedRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $parent = Split-Path -Path $cur -Parent
        if (-not $parent -or $parent -eq $cur) { break }
        $cur = $parent.TrimEnd('\')
    }
    return $true
}

function Get-WwsScheduledTaskInfo {
    param([string]$TaskName = "WindowsWindowSnapping")
    try {
        $svc = New-Object -ComObject Schedule.Service
        $svc.Connect()
        $folder = $svc.GetFolder("\")
        $task = $folder.GetTask($TaskName)
        return [PSCustomObject]@{
            Exists       = $true
            Highest      = ($task.Definition.Principal.RunLevel -eq 1)
            AccessDenied = $false
            Error        = $false
            Xml          = $task.Xml
        }
    }
    catch [System.Runtime.InteropServices.COMException] {
        $hr = $_.Exception.ErrorCode
        if ($hr -eq -2147024891) {
            return [PSCustomObject]@{ Exists = $true; Highest = $true; AccessDenied = $true; Error = $false; Xml = "" }
        }
        if ($hr -eq -2147024894 -or $hr -eq -2147024893) {
            return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $false; Xml = "" }
        }
        return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $true; Xml = "" }
    }
    catch {
        if ($_.Exception -is [System.UnauthorizedAccessException]) {
            return [PSCustomObject]@{ Exists = $true; Highest = $true; AccessDenied = $true; Error = $false; Xml = "" }
        }
        if ($_.Exception -is [System.IO.FileNotFoundException]) {
            return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $false; Xml = "" }
        }
        return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $true; Xml = "" }
    }
}

function Get-SessionWwsProcesses {
    Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $currentSessionId }
}

function Test-ProcessIsElevatedInaccessible {
    param([System.Diagnostics.Process]$Proc)
    try {
        $null = $Proc.get_Handle()
        return $false
    }
    catch {
        return $true
    }
    finally {
        try { $Proc.Dispose() } catch { }
    }
}

function Send-ControlWindowClose {
    try {
        Add-Type -Namespace WwsInstallCtrl -Name Native -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
public static extern System.IntPtr FindWindowExW(System.IntPtr hWndParent, System.IntPtr hWndChildAfter, string lpszClass, string lpszWindow);
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true)]
public static extern bool PostMessageW(System.IntPtr hWnd, uint Msg, System.UIntPtr wParam, System.IntPtr lParam);
"@ -ErrorAction SilentlyContinue
        $after = [IntPtr]::Zero
        for ($i = 0; $i -lt 16; $i++) {
            $hwnd = [WwsInstallCtrl.Native]::FindWindowExW([IntPtr]::Zero, $after, "WindowsWindowSnappingControl", $null)
            if ($hwnd -eq [IntPtr]::Zero) { break }
            $null = [WwsInstallCtrl.Native]::PostMessageW($hwnd, 0x0010, [UIntPtr]::Zero, [IntPtr]::Zero)
            $after = $hwnd
        }
    }
    catch { }
}

function Invoke-NativeQuiet {
    param(
        [string]$FilePath,
        [string[]]$Arguments = @()
    )
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = @(& $FilePath @Arguments 2>&1)
        $code = $LASTEXITCODE
        return [PSCustomObject]@{
            ExitCode = $code
            Output   = ($output | ForEach-Object { $_.ToString() }) -join "`n"
        }
    }
    catch {
        return [PSCustomObject]@{
            ExitCode = 1
            Output   = $_.Exception.Message
        }
    }
    finally {
        $ErrorActionPreference = $prevEap
    }
}

function Copy-FileWithRetry {
    param(
        [string]$Source,
        [string]$Destination,
        [int]$MaxAttempts = 10,
        [int]$DelayMs = 200
    )
    for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
        try {
            Copy-Item -LiteralPath $Source -Destination $Destination -Force
            return
        }
        catch {
            if ($attempt -ge $MaxAttempts) {
                throw "Failed to copy '$Source' to '$Destination' after $MaxAttempts attempts: $($_.Exception.Message)"
            }
            Start-Sleep -Milliseconds $DelayMs
        }
    }
}

function Remove-FileWithRetry {
    param(
        [string]$PathValue,
        [int]$MaxAttempts = 10,
        [int]$DelayMs = 200
    )
    if (-not (Test-Path -LiteralPath $PathValue)) {
        return
    }
    for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
        try {
            Remove-Item -LiteralPath $PathValue -Force
            return
        }
        catch {
            if ($attempt -ge $MaxAttempts) {
                throw "Failed to remove '$PathValue' after $MaxAttempts attempts: $($_.Exception.Message)"
            }
            Start-Sleep -Milliseconds $DelayMs
        }
    }
}

function Test-HasExistingElevatedInstall {
    $taskInfo = Get-WwsScheduledTaskInfo -TaskName "WindowsWindowSnapping"
    if ($taskInfo.Exists -and ($taskInfo.Highest -or $taskInfo.AccessDenied)) {
        return $true
    }

    $procs = @(Get-SessionWwsProcesses)
    foreach ($p in $procs) {
        if (Test-ProcessIsElevatedInaccessible -Proc $p) {
            return $true
        }
    }

    $pfDir = Join-Path $env:ProgramFiles "WindowsWindowSnapping"
    if ((Test-Path -LiteralPath (Join-Path $pfDir "wws.exe")) -or
        (Test-Path -LiteralPath (Join-Path $pfDir "wwsw.exe"))) {
        return $true
    }

    $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
    if (Test-Path -LiteralPath $uninstallRegPath) {
        try {
            $loc = (Get-ItemProperty -LiteralPath $uninstallRegPath -Name "InstallLocation" -ErrorAction SilentlyContinue).InstallLocation
            if ($loc -and (Test-IsAdminProtectedPath -PathValue $loc)) {
                return $true
            }
        }
        catch { }
    }
    return $false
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
    $normExpanded = [Environment]::ExpandEnvironmentVariables($Directory).TrimEnd('\')
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try {
        $raw = $envKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $parts = @()
        if ($raw) {
            $parts = @($raw -split ';' | Where-Object { $_ -and $_.Trim() -ne '' })
        }
        foreach ($p in $parts) {
            $expanded = [Environment]::ExpandEnvironmentVariables($p).TrimEnd('\')
            if ($expanded.Equals($normExpanded, [System.StringComparison]::OrdinalIgnoreCase)) {
                return $false
            }
        }
        $updated = (@($parts) + $Directory.TrimEnd('\')) -join ';'
        $envKey.SetValue("Path", $updated, [Microsoft.Win32.RegistryValueKind]::ExpandString)
        return $true
    }
    finally {
        $envKey.Close()
    }
}

function Remove-DirectoryFromUserPath {
    param([string]$Directory)
    $normExpanded = [Environment]::ExpandEnvironmentVariables($Directory).TrimEnd('\')
    $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    if (-not $envKey) { return $false }
    try {
        $raw = $envKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (-not $raw) { return $false }
        $parts = @($raw -split ';' | Where-Object { $_ -and $_.Trim() -ne '' })
        $filtered = @($parts | Where-Object {
            -not [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\').Equals($normExpanded, [System.StringComparison]::OrdinalIgnoreCase)
        })
        if ($filtered.Count -eq $parts.Count) {
            return $false
        }
        $envKey.SetValue("Path", ($filtered -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
        return $true
    }
    finally {
        $envKey.Close()
    }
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

function Write-SelfContainedUninstallVbs {
    param([string]$TargetDir)
    $vbsPath = Join-Path $TargetDir "uninstall.vbs"
    $content = @'
Option Explicit
Dim fso, shell, installDir, uiScript, psExe, cmd
Set fso = CreateObject("Scripting.FileSystemObject")
Set shell = CreateObject("WScript.Shell")
installDir = fso.GetParentFolderName(WScript.ScriptFullName)
uiScript = fso.BuildPath(installDir, "installer-ui.ps1")
psExe = shell.ExpandEnvironmentStrings("%SystemRoot%") & "\System32\WindowsPowerShell\v1.0\powershell.exe"
shell.CurrentDirectory = shell.ExpandEnvironmentStrings("%TEMP%")
cmd = """" & psExe & """ -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -STA -File """ & uiScript & """ -Mode Uninstall -InstallDir """ & installDir & """"
shell.Run cmd, 0, False
'@
    Set-Content -LiteralPath $vbsPath -Value $content -Encoding ASCII
    return $vbsPath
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

# Resolve default InstallDir:
# - Elevated installs live in %ProgramFiles%\WindowsWindowSnapping (admin-write-protected)
#   so a HighestAvailable logon task never runs a user-writable binary.
# - Standard (-Standard) installs live in %LOCALAPPDATA%\WindowsWindowSnapping.
if (-not $InstallDir) {
    if ($useElevated) {
        $InstallDir = Join-Path $env:ProgramFiles "WindowsWindowSnapping"
    }
    else {
        $InstallDir = Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"
    }
}
$InstallDir = Normalize-DirectoryPath -PathValue $InstallDir

function Get-PrebuiltReleaseBinary {
    param(
        [string]$RepoName = "NathanJMF/WindowsWindowSnapping"
    )
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }
    catch { }

    $stageDir = Join-Path $env:TEMP ("wws-release-dl-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    try {
        $headers = @{ "User-Agent" = "WindowsWindowSnapping-Installer" }
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$RepoName/releases/latest" -Headers $headers -TimeoutSec 15
        $zipAssets = @($release.assets | Where-Object { $_.name -match '\.zip$' })
        $asset = @($zipAssets | Where-Object { $_.name -match '^WindowsWindowSnapping-.*-win64\.zip$' }) | Select-Object -First 1
        if (-not $asset -and $zipAssets.Count -eq 1) {
            $asset = $zipAssets[0]
        }
        if (-not $asset) {
            throw "No Windows release archive found in latest GitHub Release."
        }

        $zipPath = Join-Path $stageDir "release.zip"
        $extractDir = Join-Path $stageDir "pkg"
        Write-Host "[wws-install] Downloading prebuilt release $($asset.name) ($($release.tag_name))..."
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -Headers $headers -UseBasicParsing
        Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force

        $exe = Get-ChildItem -LiteralPath $extractDir -Recurse -Filter "wws.exe" | Select-Object -First 1
        if (-not $exe) {
            throw "Downloaded release archive did not contain wws.exe."
        }
        return [PSCustomObject]@{
            StageDir   = $stageDir
            BinaryPath = $exe.FullName
        }
    }
    catch {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
        throw
    }
}

$wasRunning = $false
$hadExistingTask = $false
$previousTaskXml = ""
$taskOverwritten = $false
$previousLaunchExe = ""
$stoppedExistingDaemon = $false
$launchAttempted = $false
$stagedBackups = @()
$downloadedStageDir = ""
$scriptExitCode = 0

try {
    # Guardrail: elevated installs must target an admin-write-protected Program Files folder (no reparse points, no non-admin write ACEs).
    if ($useElevated -and -not (Test-IsAdminProtectedPath -PathValue $InstallDir)) {
        throw "Refusing elevated install into user-writable or unprotected directory '$InstallDir'. Use the default Program Files location (omit -InstallDir) or pass -Standard for a per-user install."
    }

    # Guardrail: refuse -Standard install when an elevated install is already active (even if launched from an Admin prompt).
    if (-not $useElevated -and (Test-HasExistingElevatedInstall)) {
        throw "An elevated WindowsWindowSnapping installation is currently active. Run Install.vbs (elevated) to update it in place, or run Uninstall.vbs first before switching to -Standard."
    }

    # 1. Build release binaries as the normal user BEFORE any UAC elevation
    #    so cargo/rustup use the user's own toolchain and target/ stays user-owned.
    #    If cargo is not installed and no local binaries exist, automatically
    #    download the latest prebuilt GitHub Release.
    if (-not $BinaryPath) {
        $hasCargoToml = Test-Path -LiteralPath (Join-Path $repoRoot "Cargo.toml")
        $hasCargo = $null -ne (Get-Command cargo -ErrorAction SilentlyContinue)
        if (-not $NoBuild -and $hasCargoToml -and $hasCargo) {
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
            elseif (-not $NoBuild -and -not $hasCargo) {
                Write-Host "[wws-install] Cargo is not installed; downloading prebuilt release binaries..."
                $dl = Get-PrebuiltReleaseBinary
                $downloadedStageDir = $dl.StageDir
                $BinaryPath = $dl.BinaryPath
            }
        }
    }

    $resolvedBinary = (Resolve-Path -LiteralPath $BinaryPath -ErrorAction Stop).Path

    # 2. Self-elevate via UAC when elevated install is requested and we are not yet admin.
    if ($useElevated -and -not (Test-IsElevated)) {
        if ($NoElevate) {
            throw "Elevated install requires an Administrator PowerShell prompt (re-run as Admin or pass -Standard)."
        }

        $callerSid = Get-CurrentUserSid
        Write-Host "[wws-install] Requesting Administrator permission (UAC) to install into Program Files and register the elevated logon task..."
        $argList = @(
            "-NoProfile",
            "-ExecutionPolicy", "Bypass",
            "-File", "`"$PSCommandPath`"",
            "-InstallDir", "`"$InstallDir`"",
            "-BinaryPath", "`"$resolvedBinary`"",
            "-NoBuild",
            "-Elevated",
            "-NoElevate",
            "-InitiatingUserSid", "`"$callerSid`""
        )
        if ($NoAutoStart) { $argList += "-NoAutoStart" }
        if ($NoStart) { $argList += "-NoStart" }
        if ($NoPath) { $argList += "-NoPath" }
        if ($NoShortcuts) { $argList += "-NoShortcuts" }
        if ($NoAppsEntry) { $argList += "-NoAppsEntry" }
        if ($FullDisableSnap) { $argList += "-FullDisableSnap" }
        if ($PauseOnExit) { $argList += "-PauseOnExit" }

        $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList $argList -PassThru -Wait
        # Elevated child already handles PauseOnExit (for both success and error), so avoid double pause in parent.
        $PauseOnExit = $false
        $scriptExitCode = $proc.ExitCode
        if ($scriptExitCode -ne 0) {
            Write-Host "[wws-install] Elevated installation exited with code $scriptExitCode." -ForegroundColor Red
        }
        exit $scriptExitCode
    }

    # Verify UAC did not switch to a different Windows user account (whose HKCU/Start Menu/PATH would not match the desktop user).
    if ($InitiatingUserSid) {
        $currentSid = Get-CurrentUserSid
        if (-not $currentSid.Equals($InitiatingUserSid, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Elevated installation ran under a different Windows account than the interactive desktop user. To install elevated, elevate with your own Administrator account; otherwise run '.\installer\install.ps1 -Standard' for a per-user install."
        }
    }

    $sourceDir = Split-Path -Path $resolvedBinary -Parent
    $sourceGuiBinary = Join-Path $sourceDir "wwsw.exe"
    $hasGuiBinary = Test-Path -LiteralPath $sourceGuiBinary
    Write-Host "[wws-install] Source CLI binary : $resolvedBinary"
    if ($hasGuiBinary) {
        Write-Host "[wws-install] Source GUI binary : $sourceGuiBinary"
    }

    $installedExe = Join-Path $InstallDir "wws.exe"
    $installedGuiExe = Join-Path $InstallDir "wwsw.exe"
    $legacyDir = Normalize-DirectoryPath -PathValue (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping")
    $migratingFromLegacy = (-not $legacyDir.Equals($InstallDir, [System.StringComparison]::OrdinalIgnoreCase)) -and (
        (Test-Path -LiteralPath (Join-Path $legacyDir "wws.exe")) -or
        (Test-Path -LiteralPath (Join-Path $legacyDir "wwsw.exe"))
    )

    $isUpdate = (Test-Path -LiteralPath $installedExe) -or (Test-Path -LiteralPath $installedGuiExe) -or $migratingFromLegacy
    if ($isUpdate) {
        Write-Host "[wws-install] Existing installation detected; updating in place..."
        Send-InstallProgress -Percent 48 -Status "Existing installation detected; updating in place..." -Detail "Target: $InstallDir"
    }
    else {
        Send-InstallProgress -Percent 48 -Status "Preparing installation..." -Detail "Target: $InstallDir"
    }

    $taskName = "WindowsWindowSnapping"
    $taskInfo = Get-WwsScheduledTaskInfo -TaskName $taskName
    $hadExistingTask = $taskInfo.Exists
    if ($taskInfo.Exists -and $taskInfo.Xml) {
        $previousTaskXml = $taskInfo.Xml
    }

    # 3. Gracefully stop any currently running wwsw/wws instance in this session before replacing binaries.
    #    Uses Win32 WM_CLOSE to WindowsWindowSnappingControl directly so elevated install never runs an untrusted binary.
    $running = @(Get-SessionWwsProcesses)
    if ($running.Count -gt 0) {
        $wasRunning = $true
        foreach ($p in $running) {
            try {
                if (-not $previousLaunchExe -and $p.Path) {
                    $previousLaunchExe = $p.Path
                }
            }
            catch { }
        }
        Write-Host "[wws-install] Gracefully stopping running wws/wwsw process(es)..."
        Send-InstallProgress -Percent 55 -Status "Stopping running background service..." -Detail "Sending graceful WM_CLOSE to active wws/wwsw instance"
        Send-ControlWindowClose

        foreach ($p in $running) {
            try {
                if (-not $p.HasExited) {
                    $null = $p.CloseMainWindow()
                }
            }
            catch { }
        }

        $deadline = (Get-Date).AddMilliseconds(2500)
        while ((Get-Date) -lt $deadline) {
            if (@(Get-SessionWwsProcesses).Count -eq 0) {
                break
            }
            Start-Sleep -Milliseconds 150
        }

        $stillRunning = @(Get-SessionWwsProcesses)
        if ($stillRunning.Count -gt 0) {
            Write-Host "[wws-install] Force-stopping remaining wws/wwsw process(es)..."
            $stillRunning | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 400
        }

        if (@(Get-SessionWwsProcesses).Count -gt 0) {
            throw "Could not stop running wws/wwsw process(es) before replacing binaries."
        }
        $stoppedExistingDaemon = $true
    }

    # 4. Stage backups and copy binaries into InstallDir (keep backups until task registration & startup succeed).
    Send-InstallProgress -Percent 66 -Status "Installing binaries to $InstallDir..." -Detail "Copying wws.exe and wwsw.exe"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    if ($useElevated -and -not (Test-IsAdminProtectedPath -PathValue $InstallDir)) {
        throw "Install directory '$InstallDir' failed admin write-protection check after creation."
    }

    foreach ($existingPath in @($installedExe, $installedGuiExe)) {
        if (Test-Path -LiteralPath $existingPath) {
            $bak = "$existingPath.bak"
            Copy-FileWithRetry -Source $existingPath -Destination $bak
            $stagedBackups += @{ Target = $existingPath; Backup = $bak }
        }
    }

    Copy-FileWithRetry -Source $resolvedBinary -Destination $installedExe
    Write-Host "[wws-install] Installed CLI binary to : $installedExe"

    if ($hasGuiBinary) {
        Copy-FileWithRetry -Source $sourceGuiBinary -Destination $installedGuiExe
        Write-Host "[wws-install] Installed GUI binary to : $installedGuiExe"
    }
    elseif (Test-Path -LiteralPath $installedGuiExe) {
        Remove-FileWithRetry -PathValue $installedGuiExe
        Write-Host "[wws-install] Removed stale GUI binary : $installedGuiExe"
    }

    if ($useElevated -and -not (Test-IsAdminProtectedPath -PathValue $installedExe)) {
        throw "Installed CLI binary '$installedExe' failed admin write-protection verification."
    }

    $sourceUninstallPs1 = Join-Path $PSScriptRoot "uninstall.ps1"
    $installedUninstallPs1 = Join-Path $InstallDir "uninstall.ps1"
    if (Test-Path -LiteralPath $sourceUninstallPs1) {
        Copy-FileWithRetry -Source $sourceUninstallPs1 -Destination $installedUninstallPs1
    }
    $sourceInstallerUiPs1 = Join-Path $PSScriptRoot "installer-ui.ps1"
    $installedInstallerUiPs1 = Join-Path $InstallDir "installer-ui.ps1"
    $hasGuiUninstaller = $false
    if (Test-Path -LiteralPath $sourceInstallerUiPs1) {
        Copy-FileWithRetry -Source $sourceInstallerUiPs1 -Destination $installedInstallerUiPs1
        $hasGuiUninstaller = $true
    }
    $installedUninstallCmd = Write-SelfContainedUninstallCmd -TargetDir $InstallDir
    $installedUninstallVbs = if ($hasGuiUninstaller) { Write-SelfContainedUninstallVbs -TargetDir $InstallDir } else { "" }
    Write-Host "[wws-install] Installed uninstaller to: $installedUninstallCmd"

    # 5. Register logon scheduled task (unless -NoAutoStart)
    $taskRegistered = $false
    if (-not $NoAutoStart) {
        $installArgs = @("install")
        if ($useElevated) {
            $installArgs += "--elevated"
        }

        $modeLabel = if ($useElevated) { "elevated" } else { "standard" }
        Write-Host "[wws-install] Registering logon task ($modeLabel)..."
        Send-InstallProgress -Percent 76 -Status "Registering Windows logon task..." -Detail "Mode: $modeLabel"
        $taskRes = Invoke-NativeQuiet -FilePath $installedExe -Arguments $installArgs
        if ($taskRes.ExitCode -ne 0) {
            throw "Failed to register logon task via '$installedExe $($installArgs -join ' ')' (exit code $($taskRes.ExitCode)): $($taskRes.Output)"
        }
        $taskRegistered = $true
        $taskOverwritten = $true
    }

    # 6. Register Windows Settings -> Apps -> Installed Apps entry (per-user HKCU)
    if (-not $NoAppsEntry) {
        Send-InstallProgress -Percent 83 -Status "Updating Settings -> Apps and Start Menu..." -Detail "Registering Installed Apps entry"
        $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
        $version = Get-CrateVersion -Root $repoRoot
        $totalBytes = (Get-ChildItem -LiteralPath $InstallDir -File -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum
        if (-not $totalBytes) { $totalBytes = 0 }
        $estimatedKB = [int][Math]::Max(1, [Math]::Ceiling(($totalBytes) / 1024.0))
        $displayIcon = if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe }
        $wscriptExe = Join-Path $env:SystemRoot "System32\wscript.exe"
        $uninstallCommand = if ($installedUninstallVbs -and (Test-Path -LiteralPath $wscriptExe)) {
            "`"$wscriptExe`" //B //Nologo `"$installedUninstallVbs`""
        }
        else {
            "`"$installedUninstallCmd`""
        }

        New-Item -Path $uninstallRegPath -Force | Out-Null
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayName" -Value "Windows Window Snapping"
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayVersion" -Value $version
        Set-ItemProperty -Path $uninstallRegPath -Name "Publisher" -Value "NathanJMF"
        Set-ItemProperty -Path $uninstallRegPath -Name "InstallLocation" -Value $InstallDir
        Set-ItemProperty -Path $uninstallRegPath -Name "DisplayIcon" -Value $displayIcon
        Set-ItemProperty -Path $uninstallRegPath -Name "UninstallString" -Value $uninstallCommand
        Set-ItemProperty -Path $uninstallRegPath -Name "QuietUninstallString" -Value "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$installedUninstallPs1`" -InstallDir `"$InstallDir`" -Quiet"
        Set-ItemProperty -Path $uninstallRegPath -Name "URLInfoAbout" -Value "https://github.com/NathanJMF/WindowsWindowSnapping"
        Set-ItemProperty -Path $uninstallRegPath -Name "NoModify" -Value 1 -Type DWord
        Set-ItemProperty -Path $uninstallRegPath -Name "NoRepair" -Value 1 -Type DWord
        Set-ItemProperty -Path $uninstallRegPath -Name "EstimatedSize" -Value $estimatedKB -Type DWord
        Write-Host "[wws-install] Registered in Windows Settings -> Apps -> Installed Apps."
    }

    # 7. Create Start Menu shortcuts
    if (-not $NoShortcuts) {
        $startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Windows Window Snapping"
        New-Item -ItemType Directory -Force -Path $startMenuDir | Out-Null
        $launchTarget = if (Test-Path -LiteralPath $installedGuiExe) { $installedGuiExe } else { $installedExe }
        $wscriptExe = Join-Path $env:SystemRoot "System32\wscript.exe"
        New-Shortcut `
            -ShortcutPath (Join-Path $startMenuDir "Windows Window Snapping.lnk") `
            -TargetPath $launchTarget `
            -Arguments "run" `
            -WorkingDirectory $InstallDir `
            -Description "Start Windows Window Snapping" `
            -WindowStyle 7
        if ($installedUninstallVbs -and (Test-Path -LiteralPath $wscriptExe)) {
            New-Shortcut `
                -ShortcutPath (Join-Path $startMenuDir "Uninstall Windows Window Snapping.lnk") `
                -TargetPath $wscriptExe `
                -Arguments "//B //Nologo `"$installedUninstallVbs`"" `
                -WorkingDirectory $InstallDir `
                -Description "Uninstall Windows Window Snapping and restore native Windows snapping"
        }
        else {
            New-Shortcut `
                -ShortcutPath (Join-Path $startMenuDir "Uninstall Windows Window Snapping.lnk") `
                -TargetPath $installedUninstallCmd `
                -WorkingDirectory $InstallDir `
                -Description "Uninstall Windows Window Snapping and restore native Windows snapping"
        }
        Write-Host "[wws-install] Added Start Menu shortcuts in: $startMenuDir"
    }

    # 8. Add InstallDir to User PATH (preserving REG_EXPAND_SZ)
    if (-not $NoPath) {
        if (Add-DirectoryToUserPath -Directory $InstallDir) {
            Broadcast-EnvironmentChange
            Write-Host "[wws-install] Added $InstallDir to your User PATH."
        }
    }

    # 9. Launch zero-console wwsw.exe right away (unless -NoStart) and verify it stays running
    if ($shouldStart) {
        $launchAttempted = $true
        Send-InstallProgress -Percent 90 -Status "Starting Windows Window Snapping..." -Detail "Launching background service and verifying health"
        if ($taskRegistered) {
            Write-Host "[wws-install] Starting via scheduled task '$taskName'..."
            $runRes = Invoke-NativeQuiet -FilePath "schtasks.exe" -Arguments @("/Run", "/TN", $taskName)
            if ($runRes.ExitCode -ne 0) {
                throw "Failed to start scheduled task '$taskName' (exit code $($runRes.ExitCode)): $($runRes.Output)"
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

        # Allow up to 15 s for first-run Windows Defender real-time scanning of freshly
        # compiled unsigned binaries + Task Scheduler startup; fast launches still
        # verify in ~500 ms.
        $verified = $false
        $verifyDeadline = (Get-Date).AddMilliseconds(15000)
        while ((Get-Date) -lt $verifyDeadline) {
            $statusRes = Invoke-NativeQuiet -FilePath $installedExe -Arguments @("status")
            if ($statusRes.ExitCode -eq 0 -and $statusRes.Output -match 'running instances\s*:\s*[1-9]') {
                # Confirm it stays alive past initial startup (catches immediate init crashes).
                Start-Sleep -Milliseconds 350
                $recheck = Invoke-NativeQuiet -FilePath $installedExe -Arguments @("status")
                if ($recheck.ExitCode -eq 0 -and $recheck.Output -match 'running instances\s*:\s*[1-9]') {
                    $verified = $true
                    break
                }
            }
            Start-Sleep -Milliseconds 250
        }
        if (-not $verified) {
            throw "WindowsWindowSnapping daemon did not stay running after launch. Run '$installedExe status' to diagnose."
        }
    }

    # 10. Commit point reached: remove rollback backups and clean up legacy LocalAppData binaries
    #     (preserving saved-settings.json or any other user files).
    foreach ($b in $stagedBackups) {
        if (Test-Path -LiteralPath $b.Backup) {
            Remove-Item -LiteralPath $b.Backup -Force -ErrorAction SilentlyContinue
        }
    }
    $stagedBackups = @()

    if ($migratingFromLegacy -and -not (Test-PathHasReparsePoint -PathValue $legacyDir)) {
        foreach ($legacyFile in @("wws.exe", "wwsw.exe", "uninstall.ps1", "uninstall.cmd", "uninstall.vbs", "installer-ui.ps1")) {
            $lp = Join-Path $legacyDir $legacyFile
            if ((Test-Path -LiteralPath $lp) -and -not (Test-PathHasReparsePoint -PathValue $lp)) {
                Remove-Item -LiteralPath $lp -Force -ErrorAction SilentlyContinue
            }
        }
        if (Remove-DirectoryFromUserPath -Directory $legacyDir) {
            Broadcast-EnvironmentChange
        }
        Write-Host "[wws-install] Migrated legacy binaries from $legacyDir to $InstallDir."
    }

    $doneVerb = if ($isUpdate) { "Update complete!" } else { "Installation complete!" }
    Send-InstallProgress -Percent 100 -Status $doneVerb -Detail "Installed to $InstallDir"
    Write-Host ""
    Write-Host "[wws-install] $doneVerb" -ForegroundColor Green
    Write-Host "  Installed to : $InstallDir"
    Write-Host "  Check status : wws status"
    Write-Host "  Stop daemon  : wws stop"
    Write-Host "  Uninstall    : Settings -> Apps -> Windows Window Snapping, Start Menu, or Uninstall.vbs"
}
catch {
    $errMsg = $_.Exception.Message
    if ($script:ProgressPipeWriter) {
        try {
            $safeErr = ($errMsg -replace '[\r\n]+', ' ').Trim()
            $script:ProgressPipeWriter.WriteLine("ERR|$safeErr")
        }
        catch { }
    }
    Write-Host ""
    Write-Host "[wws-install] ERROR: $errMsg" -ForegroundColor Red

    # Roll back staged binaries if update failed before reaching commit point
    # (stop any late-starting daemon first so locked executables can actually be
    # restored, and retain any backup whose restore copy failed for manual recovery).
    if ($stagedBackups.Count -gt 0) {
        if ($launchAttempted -and @(Get-SessionWwsProcesses).Count -gt 0) {
            Send-ControlWindowClose
            $stopDeadline = (Get-Date).AddMilliseconds(2000)
            while ((Get-Date) -lt $stopDeadline -and @(Get-SessionWwsProcesses).Count -gt 0) {
                Start-Sleep -Milliseconds 150
            }
            $lateRunning = @(Get-SessionWwsProcesses)
            if ($lateRunning.Count -gt 0) {
                $lateRunning | Stop-Process -Force -ErrorAction SilentlyContinue
                Start-Sleep -Milliseconds 300
            }
        }
        Write-Warning "Rolling back previous binaries..."
        foreach ($b in $stagedBackups) {
            if (Test-Path -LiteralPath $b.Backup) {
                $restoredOk = $false
                try {
                    Copy-FileWithRetry -Source $b.Backup -Destination $b.Target
                    $restoredOk = $true
                }
                catch { }
                if ($restoredOk) {
                    Remove-Item -LiteralPath $b.Backup -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }

    # Restore previous scheduled task definition if we overwrote it before failing.
    if ($taskOverwritten -and $previousTaskXml) {
        try {
            $svc = New-Object -ComObject Schedule.Service
            $svc.Connect()
            $folder = $svc.GetFolder("\")
            $null = $folder.RegisterTask("WindowsWindowSnapping", $previousTaskXml, 6, $null, $null, 3, $null)
        }
        catch { }
    }

    if ($stoppedExistingDaemon -and $wasRunning -and @(Get-SessionWwsProcesses).Count -eq 0) {
        Write-Warning "Installation failed after stopping the previous daemon; attempting to restart it..."
        try {
            if ($hadExistingTask) {
                $null = Invoke-NativeQuiet -FilePath "schtasks.exe" -Arguments @("/Run", "/TN", "WindowsWindowSnapping")
            }
            elseif ($previousLaunchExe -and (Test-Path -LiteralPath $previousLaunchExe) -and ((-not (Test-IsElevated)) -or (Test-IsAdminProtectedPath -PathValue $previousLaunchExe))) {
                Start-Process -FilePath $previousLaunchExe -ArgumentList @("run") -WindowStyle Hidden
            }
        }
        catch { }
    }
    $scriptExitCode = 1
}
finally {
    Close-InstallProgressPipe
    if ($downloadedStageDir -and (Test-Path -LiteralPath $downloadedStageDir)) {
        Remove-Item -LiteralPath $downloadedStageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($PauseOnExit) {
        Write-Host ""
        Write-Host "Press any key to close..."
        try { $null = $Host.UI.RawUI.ReadKey("NoEcho,IncludeKeyDown") } catch { Start-Sleep -Seconds 3 }
    }
}

if ($scriptExitCode -ne 0) {
    exit $scriptExitCode
}
