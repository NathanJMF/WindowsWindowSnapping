<#
.SYNOPSIS
    One-step uninstaller for WindowsWindowSnapping (wws.exe + wwsw.exe).

.DESCRIPTION
    Cleanly removes WindowsWindowSnapping and restores native Windows snapping:
    1. Auto-detects the installed directory (preferring `%ProgramFiles%\WindowsWindowSnapping`
       when present, then Settings -> Apps registry entry, then `%LOCALAPPDATA%\WindowsWindowSnapping`).
    2. Auto-elevates via UAC if an elevated scheduled task, elevated wws/wwsw
       process, or Program Files install directory exists (pass -NoElevate to
       suppress auto-elevation in headless tests).
    3. Gracefully stops any running `wwsw` / `wws` process in this session via
       Win32 `WM_CLOSE` to `WindowsWindowSnappingControl` (never executing a
       user-writable binary elevated), with `CloseMainWindow` + `Stop-Process -Force`
       fallback.
    4. Runs `wws.exe restore-settings` (only executing an admin-write-protected
       binary when elevated) so Windows native Snap / SPI / Explorer settings are
       restored cleanly from `saved-settings.json`, verifying the backup file is
       actually cleared before reporting success.
    5. Removes the logon scheduled task (`WindowsWindowSnapping`), Start Menu
       shortcuts, Windows Settings -> Apps -> Installed Apps entry, and User
       PATH entry (preserving `REG_EXPAND_SZ`).
    6. Removes installed files and cleans up the install directory (and any
       legacy `%LOCALAPPDATA%\WindowsWindowSnapping` binaries), deferring
       self-deletion cleanly after exit when launched from Settings -> Apps.
       If settings restoration or task removal fails, preserves the recovery
       CLI and Settings -> Apps entry and exits non-zero.

.EXAMPLE
    .\installer\uninstall.ps1
    .\installer\uninstall.ps1 -KeepConfig
#>

[CmdletBinding()]
param(
    [string]$InstallDir = "",

    [switch]$KeepConfig,

    [switch]$NoElevate,

    [switch]$Quiet,

    # Internal: SID of the interactive user who launched UAC elevation.
    [string]$InitiatingUserSid = "",

    # Internal: optional named pipe for streaming structured progress updates to installer/installer-ui.ps1.
    [string]$ProgressPipe = "",

    [switch]$PauseOnExit
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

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

function Send-UninstallProgress {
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

function Close-UninstallProgressPipe {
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

    try {
        $ownerSid = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
        if (-not (Test-IsTrustedAdminSid -SidString $ownerSid)) {
            return $false
        }
    }
    catch {
        return $false
    }

    $rules = @($acl.Access)
    if ($rules.Count -eq 0) {
        return $false
    }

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
            ErrorMessage = ""
        }
    }
    catch [System.Runtime.InteropServices.COMException] {
        $hr = $_.Exception.ErrorCode
        if ($hr -eq -2147024891) {
            return [PSCustomObject]@{ Exists = $true; Highest = $true; AccessDenied = $true; Error = $false; ErrorMessage = "" }
        }
        if ($hr -eq -2147024894 -or $hr -eq -2147024893) {
            return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $false; ErrorMessage = "" }
        }
        return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $true; ErrorMessage = $_.Exception.Message }
    }
    catch {
        if ($_.Exception -is [System.UnauthorizedAccessException]) {
            return [PSCustomObject]@{ Exists = $true; Highest = $true; AccessDenied = $true; Error = $false; ErrorMessage = "" }
        }
        if ($_.Exception -is [System.IO.FileNotFoundException]) {
            return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $false; ErrorMessage = "" }
        }
        return [PSCustomObject]@{ Exists = $false; Highest = $false; AccessDenied = $false; Error = $true; ErrorMessage = $_.Exception.Message }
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
        Add-Type -Namespace WwsUninstallCtrl -Name Native -MemberDefinition @"
[System.Runtime.InteropServices.DllImport("user32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
public static extern System.IntPtr FindWindowExW(System.IntPtr hWndParent, System.IntPtr hWndChildAfter, string lpszClass, string lpszWindow);
[System.Runtime.InteropServices.DllImport("user32.dll", SetLastError = true)]
public static extern bool PostMessageW(System.IntPtr hWnd, uint Msg, System.UIntPtr wParam, System.IntPtr lParam);
"@ -ErrorAction SilentlyContinue
        $after = [IntPtr]::Zero
        for ($i = 0; $i -lt 16; $i++) {
            $hwnd = [WwsUninstallCtrl.Native]::FindWindowExW([IntPtr]::Zero, $after, "WindowsWindowSnappingControl", $null)
            if ($hwnd -eq [IntPtr]::Zero) { break }
            $null = [WwsUninstallCtrl.Native]::PostMessageW($hwnd, 0x0010, [UIntPtr]::Zero, [IntPtr]::Zero)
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

function Resolve-InstalledDirectory {
    param([string]$RequestedDir)
    if ($RequestedDir) {
        return Normalize-DirectoryPath -PathValue $RequestedDir
    }

    # Prefer verified Program Files install before consulting user-writable HKCU InstallLocation.
    $pfDir = Join-Path $env:ProgramFiles "WindowsWindowSnapping"
    if ((Test-Path -LiteralPath (Join-Path $pfDir "wws.exe")) -or
        (Test-Path -LiteralPath (Join-Path $pfDir "wwsw.exe")) -or
        (Test-Path -LiteralPath (Join-Path $pfDir "uninstall.ps1"))) {
        return Normalize-DirectoryPath -PathValue $pfDir
    }

    $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
    if (Test-Path -LiteralPath $uninstallRegPath) {
        try {
            $loc = (Get-ItemProperty -LiteralPath $uninstallRegPath -Name "InstallLocation" -ErrorAction SilentlyContinue).InstallLocation
            if ($loc -and $loc.Trim() -ne '') {
                return Normalize-DirectoryPath -PathValue $loc
            }
        }
        catch { }
    }

    return Normalize-DirectoryPath -PathValue (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping")
}

function Test-NeedsElevationForUninstall {
    param([string]$TargetDir)

    if (Test-IsAdminProtectedPath -PathValue $TargetDir) {
        return $true
    }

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
    return $false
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

$InstallDir = Resolve-InstalledDirectory -RequestedDir $InstallDir
$deferredCleanupScript = ""
$scriptExitCode = 0

try {
    # 0. Auto-elevate cleanly via UAC if the installed task, daemon, or Program Files directory requires Admin
    if (-not (Test-IsElevated) -and -not $NoElevate -and (Test-NeedsElevationForUninstall -TargetDir $InstallDir)) {
        $callerSid = Get-CurrentUserSid
        Write-Host "[wws-uninstall] Requesting Administrator permission (UAC) to stop the elevated daemon and remove its installation..."
        $argList = @(
            "-NoProfile",
            "-ExecutionPolicy", "Bypass",
            "-File", "`"$PSCommandPath`"",
            "-InstallDir", "`"$InstallDir`"",
            "-NoElevate",
            "-InitiatingUserSid", "`"$callerSid`""
        )
        if ($KeepConfig) { $argList += "-KeepConfig" }
        if ($Quiet) { $argList += "-Quiet" }
        if ($PauseOnExit) { $argList += "-PauseOnExit" }

        $proc = Start-Process -FilePath "powershell.exe" -Verb RunAs -ArgumentList $argList -PassThru -Wait
        $PauseOnExit = $false
        $scriptExitCode = $proc.ExitCode
        exit $scriptExitCode
    }

    if ($InitiatingUserSid) {
        $currentSid = Get-CurrentUserSid
        if (-not $currentSid.Equals($InitiatingUserSid, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Elevated uninstallation ran under a different Windows account than the interactive desktop user. Elevate with the same account that installed WindowsWindowSnapping."
        }
    }

    $isElev = Test-IsElevated
    $installedExe = Join-Path $InstallDir "wws.exe"
    $installedGuiExe = Join-Path $InstallDir "wwsw.exe"
    $installedUninstallPs1 = Join-Path $InstallDir "uninstall.ps1"
    $installedUninstallCmd = Join-Path $InstallDir "uninstall.cmd"
    $installedUninstallVbs = Join-Path $InstallDir "uninstall.vbs"
    $installedInstallerUiPs1 = Join-Path $InstallDir "installer-ui.ps1"
    $legacyDir = Normalize-DirectoryPath -PathValue (Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping")
    $backupFile = Join-Path $legacyDir "saved-settings.json"

    $hadFailure = $false
    $failureReasons = @()
    $preserveRecoveryCli = $false

    # 1. Gracefully stop any running wwsw/wws process in this session via WM_CLOSE
    #    (never executing an untrusted binary as Administrator).
    Send-UninstallProgress -Percent 25 -Status "Stopping running background service..." -Detail "Target: $InstallDir"
    $running = @(Get-SessionWwsProcesses)
    if ($running.Count -gt 0) {
        Write-Host "[wws-uninstall] Gracefully stopping running wws/wwsw process(es)..."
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
            Write-Host "[wws-uninstall] Force-stopping remaining wws/wwsw process(es)..."
            $stillRunning | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Milliseconds 400
        }

        if (@(Get-SessionWwsProcesses).Count -gt 0) {
            $hadFailure = $true
            $preserveRecoveryCli = $true
            $failureReasons += "Could not stop running wws/wwsw process(es) (may require an Administrator PowerShell prompt)."
            Write-Warning $failureReasons[-1]
        }
    }

    # 2. Restore Windows snap settings and unregister logon task via trusted wws.exe if present.
    #    Security invariant: when elevated, NEVER execute a binary outside an admin-write-protected Program Files folder.
    $cliForRecovery = ""
    if (Test-Path -LiteralPath $installedExe) {
        if ((-not $isElev) -or (Test-IsAdminProtectedPath -PathValue $installedExe)) {
            $cliForRecovery = $installedExe
        }
        else {
            Write-Host "[wws-uninstall] Skipping elevated execution of non-Program-Files binary '$installedExe'."
        }
    }

    if ($cliForRecovery) {
        Write-Host "[wws-uninstall] Restoring original Windows snap settings..."
        Send-UninstallProgress -Percent 45 -Status "Restoring native Windows snapping..." -Detail "Running wws restore-settings"
        $restoreRes = Invoke-NativeQuiet -FilePath $cliForRecovery -Arguments @("restore-settings")
        if ($restoreRes.ExitCode -ne 0) {
            $hadFailure = $true
            $preserveRecoveryCli = $true
            $msg = "wws.exe restore-settings failed (exit code $($restoreRes.ExitCode)): $($restoreRes.Output)"
            $failureReasons += $msg
            Write-Warning $msg
        }

        Write-Host "[wws-uninstall] Removing logon task via wws.exe uninstall..."
        Send-UninstallProgress -Percent 60 -Status "Removing Windows logon task..." -Detail "Unregistering scheduled task"
        $uninstRes = Invoke-NativeQuiet -FilePath $cliForRecovery -Arguments @("uninstall")
        if ($uninstRes.ExitCode -ne 0) {
            Write-Warning "wws.exe uninstall exited with code $($uninstRes.ExitCode): $($uninstRes.Output)"
        }
    }
    else {
        Write-Host "[wws-uninstall] Checking scheduled tasks and settings backup directly..."
        Send-UninstallProgress -Percent 55 -Status "Checking scheduled tasks and settings..."
    }

    # Verify saved-settings.json was actually cleared (e.g., if daemon exited cleanly it already cleared it;
    # if a crash backup remains and no trusted recovery binary could run, fail loudly instead of claiming restored).
    if (Test-Path -LiteralPath $backupFile) {
        $hadFailure = $true
        $preserveRecoveryCli = $true
        $msg = "Saved Windows snap settings backup still exists at '$backupFile'. Re-run 'wws restore-settings' as your standard user (or re-enable Snap in Windows Settings -> System -> Multitasking)."
        if ($failureReasons -notcontains $msg) {
            $failureReasons += $msg
            Write-Warning $msg
        }
    }

    # 3. Ensure no residual scheduled task remains (locale-independent Schedule.Service query)
    $taskNames = @("WindowsWindowSnapping", "WindowsWindowSnapping-Elevated")
    foreach ($tn in $taskNames) {
        $tInfo = Get-WwsScheduledTaskInfo -TaskName $tn
        if ($tInfo.AccessDenied) {
            $hadFailure = $true
            $msg = "Access denied querying scheduled task '$tn' (re-run uninstall from an Administrator prompt)."
            $failureReasons += $msg
            Write-Warning $msg
        }
        elseif ($tInfo.Error) {
            $hadFailure = $true
            $msg = "Failed to query scheduled task '$tn': $($tInfo.ErrorMessage)"
            $failureReasons += $msg
            Write-Warning $msg
        }
        elseif ($tInfo.Exists) {
            Write-Host "[wws-uninstall] Deleting residual scheduled task '$tn'..."
            $delRes = Invoke-NativeQuiet -FilePath "schtasks.exe" -Arguments @("/Delete", "/TN", $tn, "/F")
            if ($delRes.ExitCode -ne 0) {
                $hadFailure = $true
                $msg = "Could not delete scheduled task '$tn' (exit code $($delRes.ExitCode)): $($delRes.Output)"
                $failureReasons += $msg
                Write-Warning $msg
            }
        }
    }

    # 4. Remove Start Menu shortcuts
    Send-UninstallProgress -Percent 75 -Status "Removing shortcuts, Apps entry, and PATH..."
    $startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Windows Window Snapping"
    if (Test-Path -LiteralPath $startMenuDir) {
        Remove-Item -LiteralPath $startMenuDir -Recurse -Force -ErrorAction SilentlyContinue
        Write-Host "[wws-uninstall] Removed Start Menu shortcuts."
    }

    # 5. Remove Windows Settings -> Apps -> Installed Apps entry (only if uninstall succeeded cleanly)
    if (-not $hadFailure) {
        $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
        if (Test-Path -LiteralPath $uninstallRegPath) {
            Remove-Item -LiteralPath $uninstallRegPath -Force -ErrorAction SilentlyContinue
            Write-Host "[wws-uninstall] Removed Windows Settings -> Apps entry."
        }
    }

    # 6. Remove InstallDir (and legacy LocalAppData dir) from User PATH (preserving REG_EXPAND_SZ)
    $pathChanged = $false
    if (-not $preserveRecoveryCli) {
        if (Remove-DirectoryFromUserPath -Directory $InstallDir) {
            $pathChanged = $true
            Write-Host "[wws-uninstall] Removed $InstallDir from User PATH."
        }
    }
    if (-not $legacyDir.Equals($InstallDir, [System.StringComparison]::OrdinalIgnoreCase)) {
        if (Remove-DirectoryFromUserPath -Directory $legacyDir) {
            $pathChanged = $true
            Write-Host "[wws-uninstall] Removed $legacyDir from User PATH."
        }
    }
    if ($pathChanged) {
        Broadcast-EnvironmentChange
    }

    # 7. Remove binaries and installed uninstaller scripts (keep recovery CLI if restore-settings failed;
    #    refuse elevated deletion through reparse points).
    $installDirSafeToDelete = (-not $isElev) -or (-not (Test-PathHasReparsePoint -PathValue $InstallDir))
    if ($installDirSafeToDelete -and (Test-Path -LiteralPath $installedGuiExe) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $installedGuiExe))) {
        try {
            Remove-FileWithRetry -PathValue $installedGuiExe
            Write-Host "[wws-uninstall] Removed $installedGuiExe"
        }
        catch {
            $hadFailure = $true
            $failureReasons += $_.Exception.Message
            Write-Warning $_.Exception.Message
        }
    }

    if ($installDirSafeToDelete -and -not $preserveRecoveryCli -and (Test-Path -LiteralPath $installedExe) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $installedExe))) {
        try {
            Remove-FileWithRetry -PathValue $installedExe
            Write-Host "[wws-uninstall] Removed $installedExe"
        }
        catch {
            $hadFailure = $true
            $failureReasons += $_.Exception.Message
            Write-Warning $_.Exception.Message
        }
    }
    elseif ($preserveRecoveryCli -and (Test-Path -LiteralPath $installedExe)) {
        Write-Warning "Preserved '$installedExe' so you can run 'wws restore-settings' after resolving the error above."
    }

    # Clean up legacy LocalAppData directory if distinct from InstallDir (skip if reparse point when elevated)
    Send-UninstallProgress -Percent 88 -Status "Cleaning up installed files..."
    if (-not $legacyDir.Equals($InstallDir, [System.StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $legacyDir) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $legacyDir))) {
        foreach ($legacyFile in @("wwsw.exe", "uninstall.ps1", "uninstall.cmd", "uninstall.vbs", "installer-ui.ps1")) {
            $lp = Join-Path $legacyDir $legacyFile
            if ((Test-Path -LiteralPath $lp) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $lp))) {
                Remove-Item -LiteralPath $lp -Force -ErrorAction SilentlyContinue
            }
        }
        if (-not $preserveRecoveryCli) {
            $legacyCli = Join-Path $legacyDir "wws.exe"
            if ((Test-Path -LiteralPath $legacyCli) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $legacyCli))) {
                Remove-Item -LiteralPath $legacyCli -Force -ErrorAction SilentlyContinue
            }
        }
        if (-not $KeepConfig) {
            $legacyRemaining = @(Get-ChildItem -LiteralPath $legacyDir -Force -ErrorAction SilentlyContinue)
            if ($legacyRemaining.Count -eq 0) {
                Remove-Item -LiteralPath $legacyDir -Force -ErrorAction SilentlyContinue
                Write-Host "[wws-uninstall] Removed empty directory $legacyDir"
            }
        }
    }

    $runningFromInstallDir = $false
    try {
        $selfDir = Normalize-DirectoryPath -PathValue (Split-Path -Path $PSCommandPath -Parent)
        $runningFromInstallDir = $selfDir.Equals($InstallDir, [System.StringComparison]::OrdinalIgnoreCase)
    }
    catch { }

    if (-not $hadFailure -and $installDirSafeToDelete) {
        if (-not $runningFromInstallDir) {
            foreach ($helper in @($installedUninstallCmd, $installedUninstallPs1, $installedUninstallVbs, $installedInstallerUiPs1)) {
                if ((Test-Path -LiteralPath $helper) -and ((-not $isElev) -or -not (Test-PathHasReparsePoint -PathValue $helper))) {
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
            # schedule deferred cleanup via trusted System32 PowerShell (no cmd.exe / no %TEMP% CWD / literal paths)
            # in finally AFTER any PauseOnExit so the console does not race.
            $psDir = $InstallDir.Replace("'", "''")
            $psCmdFile = $installedUninstallCmd.Replace("'", "''")
            $psPs1File = $installedUninstallPs1.Replace("'", "''")
            $psVbsFile = $installedUninstallVbs.Replace("'", "''")
            $psUiFile = $installedInstallerUiPs1.Replace("'", "''")
            if ($KeepConfig) {
                $deferredCleanupScript = "Start-Sleep -Seconds 3; Remove-Item -LiteralPath '$psCmdFile','$psPs1File','$psVbsFile','$psUiFile' -Force -ErrorAction SilentlyContinue"
            }
            else {
                $deferredCleanupScript = "Start-Sleep -Seconds 3; Remove-Item -LiteralPath '$psCmdFile','$psPs1File','$psVbsFile','$psUiFile' -Force -ErrorAction SilentlyContinue; if ((Test-Path -LiteralPath '$psDir') -and @(Get-ChildItem -LiteralPath '$psDir' -Force -ErrorAction SilentlyContinue).Count -eq 0) { Remove-Item -LiteralPath '$psDir' -Force -ErrorAction SilentlyContinue }"
            }
            Write-Host "[wws-uninstall] Will clean up $InstallDir upon exit."
        }
    }

    if ($hadFailure) {
        if ($script:ProgressPipeWriter) {
            try {
                $safeErr = (($failureReasons -join '; ') -replace '[\r\n]+', ' ').Trim()
                $script:ProgressPipeWriter.WriteLine("ERR|$safeErr")
            }
            catch { }
        }
        Write-Host ""
        Write-Host "[wws-uninstall] Uninstall finished with errors:" -ForegroundColor Red
        foreach ($r in $failureReasons) {
            Write-Host "  - $r" -ForegroundColor Red
        }
        $scriptExitCode = 1
    }
    else {
        Send-UninstallProgress -Percent 100 -Status "Uninstall complete! Native Windows snapping restored." -Detail "Removed from $InstallDir"
        Write-Host ""
        Write-Host "[wws-uninstall] Uninstall complete. Native Windows snapping has been restored." -ForegroundColor Green
    }
}
catch {
    if ($script:ProgressPipeWriter) {
        try {
            $safeErr = ($_.Exception.Message -replace '[\r\n]+', ' ').Trim()
            $script:ProgressPipeWriter.WriteLine("ERR|$safeErr")
        }
        catch { }
    }
    Write-Host ""
    Write-Host "[wws-uninstall] ERROR: $($_.Exception.Message)" -ForegroundColor Red
    $scriptExitCode = 1
}
finally {
    Close-UninstallProgressPipe
    if ($PauseOnExit -and -not $Quiet) {
        Write-Host ""
        Write-Host "Press any key to close..."
        try { $null = $Host.UI.RawUI.ReadKey("NoEcho,IncludeKeyDown") } catch { Start-Sleep -Seconds 3 }
    }
    if ($deferredCleanupScript) {
        try {
            $sysRoot = $env:SystemRoot
            $psExe = Join-Path $sysRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
            $sys32 = Join-Path $sysRoot "System32"
            $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($deferredCleanupScript))
            Start-Process -FilePath $psExe -WorkingDirectory $sys32 -ArgumentList @("-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-EncodedCommand", $encoded) -WindowStyle Hidden
        }
        catch { }
    }
}

if ($scriptExitCode -ne 0) {
    exit $scriptExitCode
}
