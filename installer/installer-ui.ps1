<#
.SYNOPSIS
    Zero-console Windows 11 GUI installer, updater, and uninstaller for
    WindowsWindowSnapping.

.DESCRIPTION
    Presents a clean, dark/light-theme-aware progress window while driving
    installer/install.ps1 or installer/uninstall.ps1 cleanly without any flashing
    CMD or PowerShell console windows. Only the standard Windows UAC prompt is
    shown when Administrator elevation is required.
#>

[CmdletBinding()]
param(
    [ValidateSet("Install", "Uninstall")]
    [string]$Mode = "Install",

    [string]$InstallDir = "",

    [switch]$Standard,

    [switch]$ForceBuild,

    [switch]$NoBuild,

    [switch]$NoStart,

    [switch]$KeepConfig
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Core
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

# Native Win32/DWM helpers for Per-Monitor DPI V2, dark titlebar, and custom double-buffered progress bar.
Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing @'
using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Runtime.InteropServices;
using System.Windows.Forms;

public static class WwsUiNative {
    [DllImport("user32.dll")]
    public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);

    [DllImport("dwmapi.dll")]
    public static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

    [DllImport("dwmapi.dll")]
    public static extern int DwmGetColorizationColor(out uint color, out bool opaque);

    public static void EnablePerMonitorDpi() {
        try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch { }
    }

    public static void ApplyDarkTitleBar(IntPtr hwnd, bool dark) {
        int val = dark ? 1 : 0;
        try { DwmSetWindowAttribute(hwnd, 20, ref val, 4); } catch { }
        try { DwmSetWindowAttribute(hwnd, 19, ref val, 4); } catch { }
    }

    public static Color GetAccentColor() {
        try {
            uint c; bool op;
            if (DwmGetColorizationColor(out c, out op) == 0 && c != 0) {
                int r = (int)((c >> 16) & 0xFF);
                int g = (int)((c >> 8) & 0xFF);
                int b = (int)(c & 0xFF);
                if (r + g + b >= 90) return Color.FromArgb(255, r, g, b);
            }
        } catch { }
        return Color.FromArgb(255, 0, 120, 212);
    }
}

public class WwsProgressBar : Control {
    private float _value = 0f;
    private float _displayValue = 0f;
    private bool _indeterminate = false;
    private float _marqueePos = 0f;
    public Color TrackColor { get; set; }
    public Color FillColor { get; set; }

    public WwsProgressBar() {
        SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint | ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw, true);
        TrackColor = Color.FromArgb(255, 52, 52, 56);
        FillColor = Color.FromArgb(255, 0, 120, 212);
    }

    public float Value {
        get { return _value; }
        set {
            _value = Math.Max(0f, Math.Min(100f, value));
            Invalidate();
        }
    }

    public bool Indeterminate {
        get { return _indeterminate; }
        set {
            _indeterminate = value;
            Invalidate();
        }
    }

    public void TickAnimation() {
        bool dirty = false;
        if (_indeterminate) {
            _marqueePos += 0.028f;
            if (_marqueePos > 1.35f) _marqueePos = -0.35f;
            dirty = true;
        }
        float diff = _value - _displayValue;
        if (Math.Abs(diff) > 0.15f) {
            _displayValue += diff * 0.22f;
            dirty = true;
        } else if (_displayValue != _value) {
            _displayValue = _value;
            dirty = true;
        }
        if (dirty) Invalidate();
    }

    private static GraphicsPath RoundedRect(RectangleF r, float radius) {
        GraphicsPath p = new GraphicsPath();
        float d = Math.Min(radius * 2f, Math.Min(r.Width, r.Height));
        if (d <= 0.5f) {
            p.AddRectangle(r);
            return p;
        }
        p.AddArc(r.X, r.Y, d, d, 180, 90);
        p.AddArc(r.Right - d, r.Y, d, d, 270, 90);
        p.AddArc(r.Right - d, r.Bottom - d, d, d, 0, 90);
        p.AddArc(r.X, r.Bottom - d, d, d, 90, 90);
        p.CloseFigure();
        return p;
    }

    protected override void OnPaint(PaintEventArgs e) {
        Graphics g = e.Graphics;
        g.SmoothingMode = SmoothingMode.AntiAlias;
        RectangleF bounds = new RectangleF(0f, 0f, Width - 1f, Height - 1f);
        float radius = Height / 2f;

        using (GraphicsPath trackPath = RoundedRect(bounds, radius))
        using (SolidBrush trackBrush = new SolidBrush(TrackColor)) {
            g.FillPath(trackBrush, trackPath);
            g.SetClip(trackPath);

            if (_indeterminate) {
                float segW = Math.Max(Height * 2.5f, Width * 0.30f);
                float segX = _marqueePos * Width;
                RectangleF seg = new RectangleF(segX, 0f, segW, Height - 1f);
                using (GraphicsPath segPath = RoundedRect(seg, radius))
                using (SolidBrush fillBrush = new SolidBrush(FillColor)) {
                    g.FillPath(fillBrush, segPath);
                }
            } else if (_displayValue > 0.2f) {
                float fillW = Math.Max(Height, (Width - 1f) * (_displayValue / 100f));
                RectangleF fillRect = new RectangleF(0f, 0f, Math.Min(Width - 1f, fillW), Height - 1f);
                using (GraphicsPath fillPath = RoundedRect(fillRect, radius))
                using (SolidBrush fillBrush = new SolidBrush(FillColor)) {
                    g.FillPath(fillBrush, fillPath);
                }
            }
            g.ResetClip();
        }
    }
}

public class WwsOptionCard : Control {
    private bool _selected = false;
    private bool _hovered = false;

    public string TitleText { get; set; }
    public string BadgeText { get; set; }
    public string DescriptionText { get; set; }
    public Color CardBg { get; set; }
    public Color CardHoverBg { get; set; }
    public Color CardSelectedBg { get; set; }
    public Color CardBorder { get; set; }
    public Color AccentColor { get; set; }
    public Color TitleColor { get; set; }
    public Color MutedColor { get; set; }
    public Color BadgeBg { get; set; }
    public Color BadgeFg { get; set; }
    public bool IsLightTheme { get; set; }

    public WwsOptionCard() {
        SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint | ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
        TabStop = true;
        Cursor = Cursors.Hand;
        TitleText = "";
        BadgeText = "";
        DescriptionText = "";
    }

    public bool Selected {
        get { return _selected; }
        set {
            if (_selected != value) {
                _selected = value;
                Invalidate();
            }
        }
    }

    protected override void OnEnabledChanged(EventArgs e) {
        base.OnEnabledChanged(e);
        Cursor = Enabled ? Cursors.Hand : Cursors.Default;
        TabStop = Enabled;
        if (!Enabled) _hovered = false;
        Invalidate();
    }

    protected override void OnMouseEnter(EventArgs e) {
        base.OnMouseEnter(e);
        if (Enabled) {
            _hovered = true;
            Invalidate();
        }
    }

    protected override void OnMouseLeave(EventArgs e) {
        base.OnMouseLeave(e);
        _hovered = false;
        Invalidate();
    }

    protected override void OnGotFocus(EventArgs e) {
        base.OnGotFocus(e);
        Invalidate();
    }

    protected override void OnLostFocus(EventArgs e) {
        base.OnLostFocus(e);
        Invalidate();
    }

    protected override void OnMouseDown(MouseEventArgs e) {
        base.OnMouseDown(e);
        if (Enabled && e.Button == MouseButtons.Left) {
            Focus();
        }
    }

    protected override void OnKeyDown(KeyEventArgs e) {
        base.OnKeyDown(e);
        if (Enabled && (e.KeyCode == Keys.Space || e.KeyCode == Keys.Enter)) {
            OnClick(EventArgs.Empty);
            e.Handled = true;
        }
    }

    private static GraphicsPath RoundedRect(RectangleF r, float radius) {
        GraphicsPath p = new GraphicsPath();
        float d = Math.Min(radius * 2f, Math.Min(r.Width, r.Height));
        if (d <= 0.5f) {
            p.AddRectangle(r);
            return p;
        }
        p.AddArc(r.X, r.Y, d, d, 180, 90);
        p.AddArc(r.Right - d, r.Y, d, d, 270, 90);
        p.AddArc(r.Right - d, r.Bottom - d, d, d, 0, 90);
        p.AddArc(r.X, r.Bottom - d, d, d, 90, 90);
        p.CloseFigure();
        return p;
    }

    protected override void OnPaint(PaintEventArgs e) {
        Graphics g = e.Graphics;
        g.SmoothingMode = SmoothingMode.AntiAlias;
        g.TextRenderingHint = System.Drawing.Text.TextRenderingHint.ClearTypeGridFit;

        float s = Math.Max(1f, g.DpiX / 96f);
        float borderW = (_selected && Enabled) ? (2f * s) : (1f * s);
        float inset = borderW / 2f + 0.5f;
        RectangleF cardRect = new RectangleF(inset, inset, Width - inset * 2f - 0.5f, Height - inset * 2f - 0.5f);
        float radius = 8f * s;

        Color fillColor = !Enabled ? CardBg : (_selected ? CardSelectedBg : (_hovered ? CardHoverBg : CardBg));
        Color strokeColor = !Enabled ? CardBorder : (_selected ? AccentColor : (Focused ? AccentColor : CardBorder));

        using (GraphicsPath path = RoundedRect(cardRect, radius))
        using (SolidBrush bgBrush = new SolidBrush(fillColor))
        using (Pen borderPen = new Pen(strokeColor, borderW)) {
            g.FillPath(bgBrush, path);
            g.DrawPath(borderPen, path);
        }

        // Radio indicator circle
        float radioSize = 16f * s;
        float radioX = 14f * s;
        float radioY = 17f * s;
        RectangleF radioRect = new RectangleF(radioX, radioY, radioSize, radioSize);
        if (_selected && Enabled) {
            using (SolidBrush rb = new SolidBrush(AccentColor)) {
                g.FillEllipse(rb, radioRect);
            }
            float dotSize = 6.5f * s;
            float dotOffset = (radioSize - dotSize) / 2f;
            using (SolidBrush db = new SolidBrush(Color.White)) {
                g.FillEllipse(db, radioX + dotOffset, radioY + dotOffset, dotSize, dotSize);
            }
        } else {
            Color ringColor = Enabled ? MutedColor : CardBorder;
            using (Pen rp = new Pen(ringColor, 1.5f * s)) {
                g.DrawEllipse(rp, radioRect);
            }
        }

        float textX = 40f * s;
        float titleY = 13f * s;
        Color titleDrawColor = Enabled ? TitleColor : MutedColor;
        Color descDrawColor = Enabled ? MutedColor : Color.FromArgb(145, MutedColor);

        using (Font titleFont = new Font("Segoe UI Semibold", 9.8f, FontStyle.Regular))
        using (Font badgeFont = new Font("Segoe UI Semibold", 7.6f, FontStyle.Regular))
        using (Font descFont = new Font("Segoe UI", 8.5f, FontStyle.Regular))
        using (SolidBrush titleBrush = new SolidBrush(titleDrawColor))
        using (SolidBrush descBrush = new SolidBrush(descDrawColor))
        using (StringFormat sf = new StringFormat(StringFormatFlags.LineLimit)) {
            sf.Trimming = StringTrimming.EllipsisCharacter;
            g.DrawString(TitleText, titleFont, titleBrush, textX, titleY);

            if (!string.IsNullOrEmpty(BadgeText)) {
                SizeF titleSize = g.MeasureString(TitleText, titleFont);
                SizeF badgeSize = g.MeasureString(BadgeText, badgeFont);
                float pillX = textX + titleSize.Width + 6f * s;
                float pillH = Math.Max(18f * s, badgeSize.Height + 3f * s);
                float pillW = badgeSize.Width + 10f * s;
                float pillY = titleY + (titleSize.Height - pillH) / 2f - 0.5f * s;
                if (pillX + pillW < Width - 10f * s) {
                    RectangleF pillRect = new RectangleF(pillX, pillY, pillW, pillH);
                    Color pBg = Enabled ? BadgeBg : CardBorder;
                    Color pFg = Enabled ? BadgeFg : MutedColor;
                    using (GraphicsPath pillPath = RoundedRect(pillRect, pillH / 2f))
                    using (SolidBrush pb = new SolidBrush(pBg))
                    using (SolidBrush pfb = new SolidBrush(pFg)) {
                        g.FillPath(pb, pillPath);
                        g.DrawString(BadgeText, badgeFont, pfb, pillX + 5f * s, pillY + (pillH - badgeSize.Height) / 2f);
                    }
                }
            }

            RectangleF descRect = new RectangleF(textX, 37f * s, Width - textX - 14f * s, Height - 43f * s);
            g.DrawString(DescriptionText, descFont, descBrush, descRect, sf);
        }
    }
}
'@

[WwsUiNative]::EnablePerMonitorDpi()
[System.Windows.Forms.Application]::EnableVisualStyles()

function Test-UseLightTheme {
    try {
        $val = (Get-ItemProperty -Path "HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize" -Name "AppsUseLightTheme" -ErrorAction Stop).AppsUseLightTheme
        return ($val -eq 1)
    }
    catch {
        return $false
    }
}

function Test-IsElevated {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-CurrentUserSid {
    return [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
}

function Test-NeedsCargoBuild {
    param([string]$Root)
    $releaseCli = Join-Path $Root "target\release\wws.exe"
    $releaseGui = Join-Path $Root "target\release\wwsw.exe"
    if (-not (Test-Path -LiteralPath $releaseCli) -or -not (Test-Path -LiteralPath $releaseGui)) {
        return $true
    }
    $oldestExe = [Math]::Min((Get-Item -LiteralPath $releaseCli).LastWriteTimeUtc.Ticks, (Get-Item -LiteralPath $releaseGui).LastWriteTimeUtc.Ticks)
    $watchFiles = @()
    foreach ($f in @("Cargo.toml", "Cargo.lock")) {
        $p = Join-Path $Root $f
        if (Test-Path -LiteralPath $p) { $watchFiles += Get-Item -LiteralPath $p }
    }
    $srcDir = Join-Path $Root "src"
    if (Test-Path -LiteralPath $srcDir) {
        $watchFiles += Get-ChildItem -LiteralPath $srcDir -Recurse -File -Filter "*.rs" -ErrorAction SilentlyContinue
    }
    foreach ($wf in $watchFiles) {
        if ($wf.LastWriteTimeUtc.Ticks -gt $oldestExe) { return $true }
    }
    return $false
}

function Test-NeedsElevationForUninstall {
    param([string]$TargetDir)
    if (Test-IsElevated) { return $false }

    try {
        $pfRoot = [System.IO.Path]::GetFullPath($env:ProgramFiles).TrimEnd('\')
        if ($TargetDir) {
            $norm = [System.IO.Path]::GetFullPath($TargetDir).TrimEnd('\')
            if ($norm.StartsWith("$pfRoot\", [System.StringComparison]::OrdinalIgnoreCase)) {
                return $true
            }
        }
    }
    catch { }

    try {
        $svc = New-Object -ComObject Schedule.Service
        $svc.Connect()
        $folder = $svc.GetFolder("\")
        foreach ($tn in @("WindowsWindowSnapping", "WindowsWindowSnapping-Elevated")) {
            try {
                $t = $folder.GetTask($tn)
                if ($t.Xml -match '<RunLevel>\s*HighestAvailable\s*</RunLevel>') { return $true }
            }
            catch {
                if ($_.Exception.HResult -eq -2147024891) { return $true }
            }
        }
    }
    catch { }

    return $false
}

function Test-HasExistingElevatedInstall {
    $pfDir = Join-Path $env:ProgramFiles "WindowsWindowSnapping"
    if ((Test-Path -LiteralPath (Join-Path $pfDir "wws.exe")) -or
        (Test-Path -LiteralPath (Join-Path $pfDir "wwsw.exe"))) {
        return $true
    }

    try {
        $svc = New-Object -ComObject Schedule.Service
        $svc.Connect()
        $folder = $svc.GetFolder("\")
        foreach ($tn in @("WindowsWindowSnapping", "WindowsWindowSnapping-Elevated")) {
            try {
                $t = $folder.GetTask($tn)
                if ($t.Definition.Principal.RunLevel -eq 1 -or $t.Xml -match '<RunLevel>\s*HighestAvailable\s*</RunLevel>') {
                    return $true
                }
            }
            catch {
                if ($_.Exception.HResult -eq -2147024891) { return $true }
            }
        }
    }
    catch { }

    try {
        $sessionId = [System.Diagnostics.Process]::GetCurrentProcess().SessionId
        $procs = @(Get-Process -Name "wwsw", "wws" -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $sessionId })
        foreach ($p in $procs) {
            try {
                $null = $p.get_Handle()
            }
            catch {
                return $true
            }
            finally {
                try { $p.Dispose() } catch { }
            }
        }
    }
    catch { }

    $uninstallRegPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\WindowsWindowSnapping"
    if (Test-Path -LiteralPath $uninstallRegPath) {
        try {
            $loc = (Get-ItemProperty -LiteralPath $uninstallRegPath -Name "InstallLocation" -ErrorAction SilentlyContinue).InstallLocation
            $pfRoot = [System.IO.Path]::GetFullPath($env:ProgramFiles).TrimEnd('\')
            if ($loc) {
                $norm = [System.IO.Path]::GetFullPath($loc).TrimEnd('\')
                if ($norm.StartsWith("$pfRoot\", [System.StringComparison]::OrdinalIgnoreCase)) {
                    return $true
                }
            }
        }
        catch { }
    }

    return $false
}

function Blend-Color {
    param(
        [System.Drawing.Color]$Base,
        [System.Drawing.Color]$Tint,
        [double]$Alpha
    )
    $r = [int][Math]::Round($Base.R * (1.0 - $Alpha) + $Tint.R * $Alpha)
    $g = [int][Math]::Round($Base.G * (1.0 - $Alpha) + $Tint.G * $Alpha)
    $b = [int][Math]::Round($Base.B * (1.0 - $Alpha) + $Tint.B * $Alpha)
    return [System.Drawing.Color]::FromArgb(255, [Math]::Max(0, [Math]::Min(255, $r)), [Math]::Max(0, [Math]::Min(255, $g)), [Math]::Max(0, [Math]::Min(255, $b)))
}

function Resolve-ScriptPaths {
    $scriptDir = $PSScriptRoot
    $installPs1 = Join-Path $scriptDir "install.ps1"
    $uninstallPs1 = Join-Path $scriptDir "uninstall.ps1"
    $repoRoot = ""
    if (Test-Path -LiteralPath (Join-Path (Split-Path -Path $scriptDir -Parent) "Cargo.toml")) {
        $repoRoot = (Resolve-Path -LiteralPath (Split-Path -Path $scriptDir -Parent)).Path
    }
    elseif (Test-Path -LiteralPath (Join-Path $scriptDir "Cargo.toml")) {
        $repoRoot = $scriptDir
    }
    return [PSCustomObject]@{
        ScriptDir    = $scriptDir
        InstallPs1   = $installPs1
        UninstallPs1 = $uninstallPs1
        RepoRoot     = $repoRoot
    }
}

$paths = Resolve-ScriptPaths
$psExe = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\powershell.exe"
$isLight = Test-UseLightTheme
$accentColor = [WwsUiNative]::GetAccentColor()

# Theme palette matching Windows 11 Mica/Fluent surface colors.
if ($isLight) {
    $bgColor = [System.Drawing.Color]::FromArgb(255, 249, 249, 249)
    $panelColor = [System.Drawing.Color]::FromArgb(255, 242, 242, 245)
    $cardHoverColor = [System.Drawing.Color]::FromArgb(255, 236, 236, 241)
    $cardSelectedColor = Blend-Color -Base $bgColor -Tint $accentColor -Alpha 0.08
    $badgeBg = Blend-Color -Base $bgColor -Tint $accentColor -Alpha 0.14
    $badgeFg = $accentColor
    $fgColor = [System.Drawing.Color]::FromArgb(255, 24, 24, 27)
    $mutedColor = [System.Drawing.Color]::FromArgb(255, 96, 96, 104)
    $trackColor = [System.Drawing.Color]::FromArgb(255, 224, 224, 228)
    $btnBg = [System.Drawing.Color]::FromArgb(255, 236, 236, 240)
    $btnBorder = [System.Drawing.Color]::FromArgb(255, 206, 206, 212)
    $logBg = [System.Drawing.Color]::FromArgb(255, 255, 255, 255)
    $successColor = [System.Drawing.Color]::FromArgb(255, 16, 124, 16)
    $errorColor = [System.Drawing.Color]::FromArgb(255, 196, 43, 28)
}
else {
    $bgColor = [System.Drawing.Color]::FromArgb(255, 32, 32, 34)
    $panelColor = [System.Drawing.Color]::FromArgb(255, 40, 40, 44)
    $cardHoverColor = [System.Drawing.Color]::FromArgb(255, 48, 48, 54)
    $cardSelectedColor = Blend-Color -Base $panelColor -Tint $accentColor -Alpha 0.16
    $badgeBg = Blend-Color -Base $panelColor -Tint $accentColor -Alpha 0.24
    $badgeFg = Blend-Color -Base $accentColor -Tint ([System.Drawing.Color]::White) -Alpha 0.45
    $fgColor = [System.Drawing.Color]::FromArgb(255, 244, 244, 246)
    $mutedColor = [System.Drawing.Color]::FromArgb(255, 166, 166, 174)
    $trackColor = [System.Drawing.Color]::FromArgb(255, 58, 58, 64)
    $btnBg = [System.Drawing.Color]::FromArgb(255, 50, 50, 56)
    $btnBorder = [System.Drawing.Color]::FromArgb(255, 72, 72, 80)
    $logBg = [System.Drawing.Color]::FromArgb(255, 24, 24, 26)
    $successColor = [System.Drawing.Color]::FromArgb(255, 76, 195, 138)
    $errorColor = [System.Drawing.Color]::FromArgb(255, 240, 113, 103)
}

$hasElevatedInstall = $false
$hasStandardInstall = $false
$isUpdate = $false
if ($Mode -eq "Install") {
    $hasElevatedInstall = Test-HasExistingElevatedInstall
    $localDir = Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"
    if ((Test-Path -LiteralPath (Join-Path $localDir "wws.exe")) -or
        (Test-Path -LiteralPath (Join-Path $localDir "wwsw.exe"))) {
        $hasStandardInstall = $true
    }
    if ($hasElevatedInstall -or $hasStandardInstall) {
        $isUpdate = $true
    }
}

$showChooser = ($Mode -eq "Install") -and (-not $Standard)
$script:UseStandardMode = if ($Standard) { $true } elseif ($hasElevatedInstall) { $false } else { $true }

$windowTitle = if ($Mode -eq "Uninstall") {
    "Uninstall Windows Window Snapping"
}
elseif ($isUpdate) {
    "Update Windows Window Snapping"
}
else {
    "Install Windows Window Snapping"
}

$headerSubtitle = if ($Mode -eq "Uninstall") {
    "Removing background service and restoring native Windows snapping"
}
elseif ($isUpdate) {
    "Updating existing installation in place"
}
else {
    "Ubuntu-style keyboard & mouse window snapping for Windows"
}

$chooserSubtitle = if ($isUpdate) {
    "Choose how to update your installation"
}
else {
    "Choose how you want to install"
}

$chooserHeight = 324
$collapsedHeight = 204
$expandedHeight = 368

# Build clean DPI-scaled WinForms window.
$form = New-Object System.Windows.Forms.Form
$form.Text = $windowTitle
$form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::Dpi
$form.AutoScaleDimensions = New-Object System.Drawing.SizeF(96, 96)
$form.ClientSize = New-Object System.Drawing.Size(492, $(if ($showChooser) { $chooserHeight } else { $collapsedHeight }))
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::FixedDialog
$form.MaximizeBox = $false
$form.MinimizeBox = $true
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::CenterScreen
$form.BackColor = $bgColor
$form.ForeColor = $fgColor
$form.Font = New-Object System.Drawing.Font("Segoe UI", 9.5)

$lblTitle = New-Object System.Windows.Forms.Label
$lblTitle.Text = "Windows Window Snapping"
$lblTitle.Font = New-Object System.Drawing.Font("Segoe UI Semibold", 13.5)
$lblTitle.ForeColor = $fgColor
$lblTitle.AutoSize = $true
$lblTitle.Location = New-Object System.Drawing.Point(24, 20)
$form.Controls.Add($lblTitle)

$lblSubtitle = New-Object System.Windows.Forms.Label
$lblSubtitle.Text = if ($showChooser) { $chooserSubtitle } else { $headerSubtitle }
$lblSubtitle.Font = New-Object System.Drawing.Font("Segoe UI", 9)
$lblSubtitle.ForeColor = $mutedColor
$lblSubtitle.AutoSize = $true
$lblSubtitle.Location = New-Object System.Drawing.Point(25, 48)
$form.Controls.Add($lblSubtitle)

# --- Install-mode chooser view ---
$pnlChoice = New-Object System.Windows.Forms.Panel
$pnlChoice.Location = New-Object System.Drawing.Point(25, 78)
$pnlChoice.Size = New-Object System.Drawing.Size(442, 232)
$pnlChoice.BackColor = $bgColor
$pnlChoice.Visible = $showChooser
$form.Controls.Add($pnlChoice)

$cardStandard = New-Object WwsOptionCard
$cardStandard.Location = New-Object System.Drawing.Point(0, 2)
$cardStandard.Size = New-Object System.Drawing.Size(442, 84)
$cardStandard.TitleText = "Standard install"
$cardStandard.BadgeText = if ($hasElevatedInstall) { "Requires uninstall" } elseif ($hasStandardInstall) { "Active · No Admin" } else { "Recommended · No Admin" }
$cardStandard.DescriptionText = if ($hasElevatedInstall) { "An Admin install is active. Uninstall first if you want to switch back to Standard." } else { "No UAC prompt. Ubuntu snapping on regular apps; Admin apps keep regular Windows snapping." }
$cardStandard.CardBg = $panelColor
$cardStandard.CardHoverBg = $cardHoverColor
$cardStandard.CardSelectedBg = $cardSelectedColor
$cardStandard.CardBorder = $btnBorder
$cardStandard.AccentColor = $accentColor
$cardStandard.TitleColor = $fgColor
$cardStandard.MutedColor = $mutedColor
$cardStandard.BadgeBg = $badgeBg
$cardStandard.BadgeFg = $badgeFg
$cardStandard.IsLightTheme = $isLight
$cardStandard.Enabled = (-not $hasElevatedInstall)
$cardStandard.Selected = $script:UseStandardMode
$pnlChoice.Controls.Add($cardStandard)

$cardElevated = New-Object WwsOptionCard
$cardElevated.Location = New-Object System.Drawing.Point(0, 96)
$cardElevated.Size = New-Object System.Drawing.Size(442, 84)
$cardElevated.TitleText = "Full install (Admin)"
$cardElevated.BadgeText = if ($hasElevatedInstall) { "Active" } elseif ($hasStandardInstall) { "Upgrade · Admin apps" } else { "Snaps Admin apps" }
$cardElevated.DescriptionText = "Installs to Program Files (one-time UAC prompt). Gives Task Manager & Admin terminals Ubuntu snapping too."
$cardElevated.CardBg = $panelColor
$cardElevated.CardHoverBg = $cardHoverColor
$cardElevated.CardSelectedBg = $cardSelectedColor
$cardElevated.CardBorder = $btnBorder
$cardElevated.AccentColor = $accentColor
$cardElevated.TitleColor = $fgColor
$cardElevated.MutedColor = $mutedColor
$cardElevated.BadgeBg = $badgeBg
$cardElevated.BadgeFg = $badgeFg
$cardElevated.IsLightTheme = $isLight
$cardElevated.Selected = (-not $script:UseStandardMode)
$pnlChoice.Controls.Add($cardElevated)

$lblChoiceNote = New-Object System.Windows.Forms.Label
$lblChoiceNote.Font = New-Object System.Drawing.Font("Segoe UI", 8.5)
$lblChoiceNote.ForeColor = $mutedColor
$lblChoiceNote.AutoSize = $false
$lblChoiceNote.Size = New-Object System.Drawing.Size(244, 22)
$lblChoiceNote.Location = New-Object System.Drawing.Point(0, 198)
$lblChoiceNote.TextAlign = [System.Drawing.ContentAlignment]::MiddleLeft
$pnlChoice.Controls.Add($lblChoiceNote)

$btnCancelChoice = New-Object System.Windows.Forms.Button
$btnCancelChoice.Text = "Cancel"
$btnCancelChoice.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnCancelChoice.FlatAppearance.BorderColor = $btnBorder
$btnCancelChoice.FlatAppearance.BorderSize = 1
$btnCancelChoice.BackColor = $btnBg
$btnCancelChoice.ForeColor = $fgColor
$btnCancelChoice.Font = New-Object System.Drawing.Font("Segoe UI", 9)
$btnCancelChoice.Size = New-Object System.Drawing.Size(84, 30)
$btnCancelChoice.Location = New-Object System.Drawing.Point(254, 194)
$btnCancelChoice.Cursor = [System.Windows.Forms.Cursors]::Hand
$pnlChoice.Controls.Add($btnCancelChoice)

$btnStartInstall = New-Object System.Windows.Forms.Button
$btnStartInstall.Text = if ($isUpdate) { "Update" } else { "Install" }
$btnStartInstall.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnStartInstall.FlatAppearance.BorderColor = $accentColor
$btnStartInstall.FlatAppearance.BorderSize = 1
$btnStartInstall.BackColor = $accentColor
$btnStartInstall.ForeColor = [System.Drawing.Color]::White
$btnStartInstall.Font = New-Object System.Drawing.Font("Segoe UI Semibold", 9)
$btnStartInstall.Size = New-Object System.Drawing.Size(96, 30)
$btnStartInstall.Location = New-Object System.Drawing.Point(346, 194)
$btnStartInstall.Cursor = [System.Windows.Forms.Cursors]::Hand
$pnlChoice.Controls.Add($btnStartInstall)

function Update-InstallModeSelection {
    param([bool]$SelectStandard)
    if ($SelectStandard -and $hasElevatedInstall) {
        $SelectStandard = $false
    }
    $script:UseStandardMode = $SelectStandard
    $cardStandard.Selected = $SelectStandard
    $cardElevated.Selected = (-not $SelectStandard)
    if ($SelectStandard) {
        $lblChoiceNote.Text = "No UAC prompt. Upgrade to Full anytime."
    }
    else {
        $lblChoiceNote.Text = "Prompts once for Windows Administrator."
    }
}

Update-InstallModeSelection -SelectStandard $script:UseStandardMode

$cardStandard.Add_Click({
    if ($cardStandard.Enabled) {
        Update-InstallModeSelection -SelectStandard $true
    }
})

$cardElevated.Add_Click({
    Update-InstallModeSelection -SelectStandard $false
})

$cardKeyHandler = {
    param($s, $e)
    if ($e.KeyCode -eq [System.Windows.Forms.Keys]::Up -and $cardStandard.Enabled) {
        Update-InstallModeSelection -SelectStandard $true
        $cardStandard.Focus() | Out-Null
        $e.Handled = $true
    }
    elseif ($e.KeyCode -eq [System.Windows.Forms.Keys]::Down) {
        Update-InstallModeSelection -SelectStandard $false
        $cardElevated.Focus() | Out-Null
        $e.Handled = $true
    }
}
$cardStandard.Add_KeyDown($cardKeyHandler)
$cardElevated.Add_KeyDown($cardKeyHandler)

$btnCancelChoice.Add_Click({
    $form.Close()
})

# --- Progress view ---
$lblStatus = New-Object System.Windows.Forms.Label
$lblStatus.Text = "Preparing..."
$lblStatus.Font = New-Object System.Drawing.Font("Segoe UI", 9.5)
$lblStatus.ForeColor = $fgColor
$lblStatus.AutoSize = $false
$lblStatus.Size = New-Object System.Drawing.Size(392, 22)
$lblStatus.Location = New-Object System.Drawing.Point(25, 86)
$lblStatus.Visible = (-not $showChooser)
$form.Controls.Add($lblStatus)

$lblPercent = New-Object System.Windows.Forms.Label
$lblPercent.Text = ""
$lblPercent.Font = New-Object System.Drawing.Font("Segoe UI Semibold", 9)
$lblPercent.ForeColor = $mutedColor
$lblPercent.TextAlign = [System.Drawing.ContentAlignment]::MiddleRight
$lblPercent.Size = New-Object System.Drawing.Size(52, 22)
$lblPercent.Location = New-Object System.Drawing.Point(416, 86)
$lblPercent.Visible = (-not $showChooser)
$form.Controls.Add($lblPercent)

$progressBar = New-Object WwsProgressBar
$progressBar.Location = New-Object System.Drawing.Point(25, 114)
$progressBar.Size = New-Object System.Drawing.Size(442, 8)
$progressBar.TrackColor = $trackColor
$progressBar.FillColor = $accentColor
$progressBar.Indeterminate = $true
$progressBar.Visible = (-not $showChooser)
$form.Controls.Add($progressBar)

$lblHint = New-Object System.Windows.Forms.Label
$lblHint.Text = ""
$lblHint.Font = New-Object System.Drawing.Font("Segoe UI", 8.5)
$lblHint.ForeColor = $mutedColor
$lblHint.AutoSize = $false
$lblHint.Size = New-Object System.Drawing.Size(442, 18)
$lblHint.Location = New-Object System.Drawing.Point(25, 130)
$lblHint.Visible = (-not $showChooser)
$form.Controls.Add($lblHint)

$btnDetails = New-Object System.Windows.Forms.Button
$btnDetails.Text = "Show details"
$btnDetails.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnDetails.FlatAppearance.BorderColor = $btnBorder
$btnDetails.FlatAppearance.BorderSize = 1
$btnDetails.BackColor = $btnBg
$btnDetails.ForeColor = $fgColor
$btnDetails.Font = New-Object System.Drawing.Font("Segoe UI", 8.5)
$btnDetails.Size = New-Object System.Drawing.Size(102, 28)
$btnDetails.Location = New-Object System.Drawing.Point(25, 158)
$btnDetails.Visible = (-not $showChooser)
$btnDetails.Cursor = [System.Windows.Forms.Cursors]::Hand
$form.Controls.Add($btnDetails)

$btnBack = New-Object System.Windows.Forms.Button
$btnBack.Text = "Back"
$btnBack.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnBack.FlatAppearance.BorderColor = $btnBorder
$btnBack.FlatAppearance.BorderSize = 1
$btnBack.BackColor = $btnBg
$btnBack.ForeColor = $fgColor
$btnBack.Font = New-Object System.Drawing.Font("Segoe UI", 9)
$btnBack.Size = New-Object System.Drawing.Size(78, 30)
$btnBack.Location = New-Object System.Drawing.Point(196, 157)
$btnBack.Visible = $false
$btnBack.Cursor = [System.Windows.Forms.Cursors]::Hand
$form.Controls.Add($btnBack)

$btnRetry = New-Object System.Windows.Forms.Button
$btnRetry.Text = "Retry"
$btnRetry.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnRetry.FlatAppearance.BorderColor = $btnBorder
$btnRetry.FlatAppearance.BorderSize = 1
$btnRetry.BackColor = $btnBg
$btnRetry.ForeColor = $fgColor
$btnRetry.Font = New-Object System.Drawing.Font("Segoe UI", 9)
$btnRetry.Size = New-Object System.Drawing.Size(84, 30)
$btnRetry.Location = New-Object System.Drawing.Point(282, 157)
$btnRetry.Visible = $false
$btnRetry.Cursor = [System.Windows.Forms.Cursors]::Hand
$form.Controls.Add($btnRetry)

$btnClose = New-Object System.Windows.Forms.Button
$btnClose.Text = "Working..."
$btnClose.FlatStyle = [System.Windows.Forms.FlatStyle]::Flat
$btnClose.FlatAppearance.BorderColor = $btnBorder
$btnClose.FlatAppearance.BorderSize = 1
$btnClose.BackColor = $btnBg
$btnClose.ForeColor = $mutedColor
$btnClose.Font = New-Object System.Drawing.Font("Segoe UI Semibold", 9)
$btnClose.Size = New-Object System.Drawing.Size(92, 30)
$btnClose.Location = New-Object System.Drawing.Point(375, 157)
$btnClose.Enabled = $false
$btnClose.Visible = (-not $showChooser)
$btnClose.Cursor = [System.Windows.Forms.Cursors]::Hand
$form.Controls.Add($btnClose)

$txtLog = New-Object System.Windows.Forms.TextBox
$txtLog.Multiline = $true
$txtLog.ReadOnly = $true
$txtLog.ScrollBars = [System.Windows.Forms.ScrollBars]::Vertical
$txtLog.WordWrap = $true
$txtLog.BorderStyle = [System.Windows.Forms.BorderStyle]::FixedSingle
$txtLog.BackColor = $logBg
$txtLog.ForeColor = $mutedColor
$txtLog.Font = New-Object System.Drawing.Font("Consolas", 8.5)
$txtLog.Location = New-Object System.Drawing.Point(25, 202)
$txtLog.Size = New-Object System.Drawing.Size(442, 148)
$txtLog.Visible = $false
$form.Controls.Add($txtLog)

$script:DetailsExpanded = $false
$script:IsRunning = $false
$script:LastErrorMsg = ""

function Show-ChooserView {
    $script:DetailsExpanded = $false
    $lblSubtitle.Text = $chooserSubtitle
    $lblStatus.Visible = $false
    $lblPercent.Visible = $false
    $progressBar.Visible = $false
    $lblHint.Visible = $false
    $btnDetails.Visible = $false
    $btnBack.Visible = $false
    $btnRetry.Visible = $false
    $btnClose.Visible = $false
    $txtLog.Visible = $false
    $pnlChoice.Visible = $true
    $form.AcceptButton = $btnStartInstall
    $form.CancelButton = $btnCancelChoice
    $scaleY = $form.CurrentAutoScaleDimensions.Height / 96.0
    $targetH = [int][Math]::Round($chooserHeight * $scaleY)
    $form.ClientSize = New-Object System.Drawing.Size($form.ClientSize.Width, $targetH)
}

function Show-ProgressView {
    $script:DetailsExpanded = $false
    $pnlChoice.Visible = $false
    $lblSubtitle.Text = $headerSubtitle
    $lblStatus.Visible = $true
    $lblPercent.Visible = $true
    $progressBar.Visible = $true
    $lblHint.Visible = $true
    $btnDetails.Visible = $true
    $btnDetails.Text = "Show details"
    $btnBack.Visible = $false
    $btnRetry.Visible = $false
    $btnClose.Visible = $true
    $txtLog.Visible = $false
    $form.AcceptButton = $null
    $form.CancelButton = $null
    $scaleY = $form.CurrentAutoScaleDimensions.Height / 96.0
    $targetH = [int][Math]::Round($collapsedHeight * $scaleY)
    $form.ClientSize = New-Object System.Drawing.Size($form.ClientSize.Width, $targetH)
}

if ($showChooser) {
    $form.AcceptButton = $btnStartInstall
    $form.CancelButton = $btnCancelChoice
}

function Set-DetailsExpanded {
    param([bool]$Expanded)
    $script:DetailsExpanded = $Expanded
    $txtLog.Visible = $Expanded
    $btnDetails.Text = if ($Expanded) { "Hide details" } else { "Show details" }
    $scaleY = $form.CurrentAutoScaleDimensions.Height / 96.0
    $targetH = if ($Expanded) { [int][Math]::Round($expandedHeight * $scaleY) } else { [int][Math]::Round($collapsedHeight * $scaleY) }
    $form.ClientSize = New-Object System.Drawing.Size($form.ClientSize.Width, $targetH)
}

function Append-UiLog {
    param([string]$Line)
    if (-not $Line) { return }
    $ts = (Get-Date).ToString("HH:mm:ss")
    if ($txtLog.TextLength -gt 0) {
        $txtLog.AppendText("`r`n[$ts] $Line")
    }
    else {
        $txtLog.AppendText("[$ts] $Line")
    }
}

function Set-UiProgress {
    param(
        [int]$Percent = -1,
        [string]$Status = "",
        [string]$Hint = "",
        [bool]$Indeterminate = $false
    )
    if ($Status) { $lblStatus.Text = $Status }
    if ($PSBoundParameters.ContainsKey("Hint")) { $lblHint.Text = $Hint }
    $progressBar.Indeterminate = $Indeterminate
    if ($Indeterminate) {
        $lblPercent.Text = ""
    }
    elseif ($Percent -ge 0) {
        $progressBar.Value = $Percent
        $lblPercent.Text = "$Percent%"
    }
}

function Set-UiComplete {
    param(
        [bool]$Success,
        [string]$StatusText,
        [string]$HintText = ""
    )
    $script:IsRunning = $false
    $progressBar.Indeterminate = $false
    $progressBar.Value = 100
    $lblPercent.Text = if ($Success) { "100%" } else { "" }
    $lblStatus.Text = $StatusText
    $lblHint.Text = $HintText

    if ($Success) {
        $progressBar.FillColor = $successColor
        $lblStatus.ForeColor = $successColor
        $btnClose.Text = "Done"
        $btnClose.BackColor = $accentColor
        $btnClose.ForeColor = [System.Drawing.Color]::White
        $btnClose.FlatAppearance.BorderColor = $accentColor
        $btnClose.Enabled = $true
        $btnRetry.Visible = $false
        $btnBack.Visible = $false
        $form.AcceptButton = $btnClose
    }
    else {
        $progressBar.FillColor = $errorColor
        $lblStatus.ForeColor = $errorColor
        $btnClose.Text = "Close"
        $btnClose.BackColor = $btnBg
        $btnClose.ForeColor = $fgColor
        $btnClose.FlatAppearance.BorderColor = $btnBorder
        $btnClose.Enabled = $true
        $btnRetry.Visible = $true
        $btnBack.Visible = $showChooser
        $form.AcceptButton = $btnRetry
        if (-not $script:DetailsExpanded) {
            Set-DetailsExpanded -Expanded $true
        }
    }
}

$btnDetails.Add_Click({
    Set-DetailsExpanded -Expanded (-not $script:DetailsExpanded)
})

$btnBack.Add_Click({
    if (-not $script:IsRunning -and $showChooser) {
        Show-ChooserView
    }
})

$btnStartInstall.Add_Click({
    if (-not $script:IsRunning) {
        Show-ProgressView
        Start-Workflow
    }
})

$btnClose.Add_Click({
    if (-not $script:IsRunning) {
        $form.Close()
    }
})

$form.Add_FormClosing({
    param($s, $e)
    if ($script:IsRunning) {
        $e.Cancel = $true
    }
})

# Shared thread-safe queue for progress pipe messages and child output.
$script:MsgQueue = New-Object "System.Collections.Concurrent.ConcurrentQueue[string]"
$script:ActiveProc = $null
$script:ActiveStage = "idle" # idle | build | run | done
$script:BuildOutTask = $null
$script:BuildErrTask = $null
$script:PipeServer = $null
$script:PipeReader = $null
$script:PipeWaitAsync = $null
$script:PipeReadTask = $null
$script:PipeName = ""
$script:DownloadedStageDir = ""

function Get-PrebuiltReleaseForUi {
    param([string]$RepoName = "NathanJMF/WindowsWindowSnapping")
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
            throw "No prebuilt Windows archive found in the latest GitHub Release."
        }
        $zipPath = Join-Path $stageDir "release.zip"
        $extractDir = Join-Path $stageDir "pkg"
        Append-UiLog "Downloading $($asset.name) ($($release.tag_name))..."
        [System.Windows.Forms.Application]::DoEvents()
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

function Stop-ProgressPipe {
    if ($script:PipeReader) {
        try { $script:PipeReader.Dispose() } catch { }
        $script:PipeReader = $null
    }
    if ($script:PipeServer) {
        try { $script:PipeServer.Dispose() } catch { }
        $script:PipeServer = $null
    }
    $script:PipeWaitAsync = $null
    $script:PipeReadTask = $null
    $script:PipeName = ""
}

function Start-ProgressPipe {
    Stop-ProgressPipe
    $name = "wws-progress-" + [Guid]::NewGuid().ToString("N")
    $srv = New-Object System.IO.Pipes.NamedPipeServerStream(
        $name,
        [System.IO.Pipes.PipeDirection]::In,
        1,
        [System.IO.Pipes.PipeTransmissionMode]::Byte,
        [System.IO.Pipes.PipeOptions]::Asynchronous
    )
    $script:PipeName = $name
    $script:PipeServer = $srv
    $script:PipeWaitAsync = $srv.BeginWaitForConnection($null, $null)
    return $name
}

function Poll-ProgressPipe {
    if (-not $script:PipeServer) { return }

    if ($script:PipeWaitAsync) {
        if ($script:PipeWaitAsync.IsCompleted) {
            try {
                $script:PipeServer.EndWaitForConnection($script:PipeWaitAsync)
                $script:PipeWaitAsync = $null
                $script:PipeReader = New-Object System.IO.StreamReader($script:PipeServer, [System.Text.Encoding]::UTF8)
                $script:PipeReadTask = $script:PipeReader.ReadLineAsync()
            }
            catch {
                Stop-ProgressPipe
                return
            }
        }
        else {
            return
        }
    }

    while ($script:PipeReadTask -and $script:PipeReadTask.IsCompleted) {
        $line = $null
        try {
            if ($script:PipeReadTask.Status -eq [System.Threading.Tasks.TaskStatus]::RanToCompletion) {
                $line = $script:PipeReadTask.Result
            }
        }
        catch {
            $line = $null
        }
        if ($null -eq $line) {
            Stop-ProgressPipe
            return
        }
        $script:MsgQueue.Enqueue($line)
        try {
            $script:PipeReadTask = $script:PipeReader.ReadLineAsync()
        }
        catch {
            Stop-ProgressPipe
            return
        }
    }
}

function Start-InstallElevationStep {
    param([string]$ResolvedBinary)

    $useElevated = -not $script:UseStandardMode
    $pipeName = Start-ProgressPipe

    $argList = @(
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy", "Bypass",
        "-WindowStyle", "Hidden",
        "-File", "`"$($paths.InstallPs1)`"",
        "-BinaryPath", "`"$ResolvedBinary`"",
        "-NoBuild",
        "-ProgressPipe", "`"$pipeName`""
    )
    if ($InstallDir) {
        $argList += @("-InstallDir", "`"$InstallDir`"")
    }
    if ($useElevated) {
        $callerSid = Get-CurrentUserSid
        $argList += @("-Elevated", "-NoElevate", "-InitiatingUserSid", "`"$callerSid`"")
    }
    else {
        $argList += "-Standard"
    }
    if ($NoStart) { $argList += "-NoStart" }

    try {
        if ($useElevated -and -not (Test-IsElevated)) {
            Set-UiProgress -Percent 40 -Status "Waiting for Administrator approval..." -Hint "Approve the Windows UAC prompt to install into Program Files" -Indeterminate $true
            Append-UiLog "Requesting Administrator approval (UAC)..."
            $proc = Start-Process -FilePath $psExe -Verb RunAs -WindowStyle Hidden -ArgumentList $argList -PassThru
        }
        else {
            Set-UiProgress -Percent 45 -Status "Installing Windows Window Snapping..." -Hint "" -Indeterminate $false
            Append-UiLog "Launching installer..."
            $psi = New-Object System.Diagnostics.ProcessStartInfo
            $psi.FileName = $psExe
            $psi.Arguments = ($argList -join " ")
            $psi.UseShellExecute = $false
            $psi.CreateNoWindow = $true
            $psi.WindowStyle = [System.Diagnostics.ProcessWindowStyle]::Hidden
            $proc = [System.Diagnostics.Process]::Start($psi)
        }
        $script:ActiveProc = $proc
        $script:ActiveStage = "run"
    }
    catch {
        Stop-ProgressPipe
        $ex = $_.Exception
        $isCancelled = ($ex -is [System.ComponentModel.Win32Exception] -and $ex.NativeErrorCode -eq 1223) -or
                       ($ex.InnerException -is [System.ComponentModel.Win32Exception] -and $ex.InnerException.NativeErrorCode -eq 1223) -or
                       ($ex.Message -match 'canceled by the user|cancelled by the user')
        if ($isCancelled) {
            Append-UiLog "Administrator approval was cancelled by the user."
            $cancelHint = if ($showChooser -and -not $hasElevatedInstall) {
                "No changes were made. Click Retry, or Back to choose Standard install."
            }
            else {
                "No changes were made. Click Retry to try again."
            }
            Set-UiComplete -Success $false -StatusText "Administrator approval cancelled" -HintText $cancelHint
        }
        else {
            Append-UiLog "Failed to launch installer: $($ex.Message)"
            Set-UiComplete -Success $false -StatusText "Could not start installer" -HintText $ex.Message
        }
    }
}

function Start-Workflow {
    $script:IsRunning = $true
    $script:LastErrorMsg = ""
    $script:ActiveProc = $null
    $script:ActiveStage = "idle"
    $progressBar.FillColor = $accentColor
    $lblStatus.ForeColor = $fgColor
    $btnClose.Enabled = $false
    $btnClose.Text = "Working..."
    $btnClose.BackColor = $btnBg
    $btnClose.ForeColor = $mutedColor
    $btnClose.FlatAppearance.BorderColor = $btnBorder
    $btnRetry.Visible = $false
    $btnBack.Visible = $false
    $txtLog.Clear()

    if ($Mode -eq "Install") {
        if (-not (Test-Path -LiteralPath $paths.InstallPs1)) {
            Append-UiLog "Missing installer script: $($paths.InstallPs1)"
            Set-UiComplete -Success $false -StatusText "Installer files not found" -HintText "Expected $($paths.InstallPs1)"
            return
        }

        $hasCargo = $null -ne (Get-Command cargo -ErrorAction SilentlyContinue)
        $needsBuild = $false
        if (-not $NoBuild -and $paths.RepoRoot -and $hasCargo) {
            $needsBuild = $ForceBuild -or (Test-NeedsCargoBuild -Root $paths.RepoRoot)
        }

        if ($needsBuild) {
            Set-UiProgress -Percent 15 -Status "Building release binaries..." -Hint "Compiling wws.exe and wwsw.exe (first build may take a minute)" -Indeterminate $true
            Append-UiLog "Running: cargo build --release"
            try {
                $psi = New-Object System.Diagnostics.ProcessStartInfo
                $psi.FileName = "cargo"
                $psi.Arguments = "build --release"
                $psi.WorkingDirectory = $paths.RepoRoot
                $psi.UseShellExecute = $false
                $psi.CreateNoWindow = $true
                $psi.RedirectStandardOutput = $true
                $psi.RedirectStandardError = $true
                $proc = New-Object System.Diagnostics.Process
                $proc.StartInfo = $psi
                $null = $proc.Start()
                $script:BuildOutTask = $proc.StandardOutput.ReadLineAsync()
                $script:BuildErrTask = $proc.StandardError.ReadLineAsync()
                $script:ActiveProc = $proc
                $script:ActiveStage = "build"
            }
            catch {
                Append-UiLog "Failed to start cargo: $($_.Exception.Message)"
                Set-UiComplete -Success $false -StatusText "Build failed" -HintText "Ensure Rust/Cargo is installed and on PATH."
            }
            return
        }

        $binPath = ""
        if ($paths.RepoRoot) {
            $cand = Join-Path $paths.RepoRoot "target\release\wws.exe"
            if (Test-Path -LiteralPath $cand) { $binPath = $cand }
        }
        if (-not $binPath) {
            $cand2 = Join-Path $paths.ScriptDir "wws.exe"
            if (Test-Path -LiteralPath $cand2) { $binPath = $cand2 }
            else {
                $cand3 = Join-Path (Split-Path -Path $paths.ScriptDir -Parent) "wws.exe"
                if (Test-Path -LiteralPath $cand3) { $binPath = $cand3 }
            }
        }
        if (-not $binPath -and -not $NoBuild -and -not $hasCargo) {
            Set-UiProgress -Percent 20 -Status "Downloading latest prebuilt release..." -Hint "Rust is not installed locally; fetching standalone Windows binaries" -Indeterminate $true
            [System.Windows.Forms.Application]::DoEvents()
            try {
                $dl = Get-PrebuiltReleaseForUi
                $script:DownloadedStageDir = $dl.StageDir
                $binPath = $dl.BinaryPath
            }
            catch {
                Append-UiLog "Download failed: $($_.Exception.Message)"
                Set-UiComplete -Success $false -StatusText "Could not download prebuilt release" -HintText $_.Exception.Message
                return
            }
        }
        if (-not $binPath) {
            Append-UiLog "Could not locate built wws.exe binary."
            Set-UiComplete -Success $false -StatusText "Release binaries not found" -HintText "Download a GitHub Release zip or install Rust and run again."
            return
        }

        Append-UiLog "Release binaries are up to date: $binPath"
        Start-InstallElevationStep -ResolvedBinary $binPath
    }
    else {
        # Uninstall mode
        if (-not (Test-Path -LiteralPath $paths.UninstallPs1)) {
            Append-UiLog "Missing uninstaller script: $($paths.UninstallPs1)"
            Set-UiComplete -Success $false -StatusText "Uninstaller script not found" -HintText "Expected $($paths.UninstallPs1)"
            return
        }

        $targetDir = $InstallDir
        if (-not $targetDir) {
            $pfDir = Join-Path $env:ProgramFiles "WindowsWindowSnapping"
            if (Test-Path -LiteralPath (Join-Path $pfDir "wws.exe")) {
                $targetDir = $pfDir
            }
            else {
                $targetDir = Join-Path $env:LOCALAPPDATA "WindowsWindowSnapping"
            }
        }

        $needsElev = Test-NeedsElevationForUninstall -TargetDir $targetDir
        $pipeName = Start-ProgressPipe
        $argList = @(
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy", "Bypass",
            "-WindowStyle", "Hidden",
            "-File", "`"$($paths.UninstallPs1)`"",
            "-InstallDir", "`"$targetDir`"",
            "-NoElevate",
            "-ProgressPipe", "`"$pipeName`""
        )
        if ($KeepConfig) { $argList += "-KeepConfig" }
        if ($needsElev) {
            $callerSid = Get-CurrentUserSid
            $argList += @("-InitiatingUserSid", "`"$callerSid`"")
        }

        try {
            if ($needsElev) {
                Set-UiProgress -Percent 15 -Status "Waiting for Administrator approval..." -Hint "Approve the Windows UAC prompt to remove the elevated installation" -Indeterminate $true
                Append-UiLog "Requesting Administrator approval (UAC)..."
                $proc = Start-Process -FilePath $psExe -Verb RunAs -WindowStyle Hidden -ArgumentList $argList -PassThru
            }
            else {
                Set-UiProgress -Percent 20 -Status "Uninstalling Windows Window Snapping..." -Hint "" -Indeterminate $false
                Append-UiLog "Launching uninstaller..."
                $psi = New-Object System.Diagnostics.ProcessStartInfo
                $psi.FileName = $psExe
                $psi.Arguments = ($argList -join " ")
                $psi.UseShellExecute = $false
                $psi.CreateNoWindow = $true
                $psi.WindowStyle = [System.Diagnostics.ProcessWindowStyle]::Hidden
                $proc = [System.Diagnostics.Process]::Start($psi)
            }
            $script:ActiveProc = $proc
            $script:ActiveStage = "run"
        }
        catch {
            Stop-ProgressPipe
            $ex = $_.Exception
            $isCancelled = ($ex -is [System.ComponentModel.Win32Exception] -and $ex.NativeErrorCode -eq 1223) -or
                           ($ex.InnerException -is [System.ComponentModel.Win32Exception] -and $ex.InnerException.NativeErrorCode -eq 1223) -or
                           ($ex.Message -match 'canceled by the user|cancelled by the user')
            if ($isCancelled) {
                Append-UiLog "Administrator approval was cancelled by the user."
                Set-UiComplete -Success $false -StatusText "Administrator approval cancelled" -HintText "Uninstall did not run. Click Retry to try again."
            }
            else {
                Append-UiLog "Failed to launch uninstaller: $($ex.Message)"
                Set-UiComplete -Success $false -StatusText "Could not start uninstaller" -HintText $ex.Message
            }
        }
    }
}

$btnRetry.Add_Click({
    if (-not $script:IsRunning) {
        Start-Workflow
    }
})

function Poll-BuildOutput {
    if ($script:ActiveStage -ne "build" -or -not $script:ActiveProc) { return }
    while ($script:BuildOutTask -and $script:BuildOutTask.IsCompleted) {
        $line = $null
        try {
            if ($script:BuildOutTask.Status -eq [System.Threading.Tasks.TaskStatus]::RanToCompletion) {
                $line = $script:BuildOutTask.Result
            }
        }
        catch { $line = $null }
        if ($null -eq $line) {
            $script:BuildOutTask = $null
            break
        }
        $script:MsgQueue.Enqueue("LOG|" + $line)
        try { $script:BuildOutTask = $script:ActiveProc.StandardOutput.ReadLineAsync() } catch { $script:BuildOutTask = $null; break }
    }
    while ($script:BuildErrTask -and $script:BuildErrTask.IsCompleted) {
        $line = $null
        try {
            if ($script:BuildErrTask.Status -eq [System.Threading.Tasks.TaskStatus]::RanToCompletion) {
                $line = $script:BuildErrTask.Result
            }
        }
        catch { $line = $null }
        if ($null -eq $line) {
            $script:BuildErrTask = $null
            break
        }
        $script:MsgQueue.Enqueue("LOG|" + $line)
        try { $script:BuildErrTask = $script:ActiveProc.StandardError.ReadLineAsync() } catch { $script:BuildErrTask = $null; break }
    }
}

# 60 Hz UI timer to animate progress bar smoothly and drain pipe / child status without blocking.
$uiTimer = New-Object System.Windows.Forms.Timer
$uiTimer.Interval = 16
$uiTimer.Add_Tick({
    $progressBar.TickAnimation()
    Poll-ProgressPipe
    Poll-BuildOutput

    $msg = ""
    while ($script:MsgQueue.TryDequeue([ref]$msg)) {
        if ($msg.StartsWith("STEP|")) {
            $parts = $msg.Split("|", 4)
            $pct = 0
            [void][int]::TryParse($parts[1], [ref]$pct)
            $st = if ($parts.Length -ge 3) { $parts[2] } else { "" }
            $dt = if ($parts.Length -ge 4) { $parts[3] } else { "" }
            Set-UiProgress -Percent $pct -Status $st -Hint $dt -Indeterminate $false
            Append-UiLog ($st + $(if ($dt) { " ($dt)" } else { "" }))
        }
        elseif ($msg.StartsWith("ERR|")) {
            $errText = $msg.Substring(4)
            $script:LastErrorMsg = $errText
            Append-UiLog "ERROR: $errText"
        }
        elseif ($msg.StartsWith("LOG|")) {
            $logLine = $msg.Substring(4).Trim()
            if ($logLine) {
                Append-UiLog $logLine
                if ($logLine -match 'Compiling\s+(\S+)') {
                    $lblHint.Text = "Compiling $($Matches[1])..."
                }
            }
        }
    }

    if ($script:ActiveProc -and $script:ActiveProc.HasExited) {
        if ($script:ActiveStage -eq "build") {
            Poll-BuildOutput
            $script:BuildOutTask = $null
            $script:BuildErrTask = $null
        }
        $exitCode = $script:ActiveProc.ExitCode
        $stage = $script:ActiveStage
        try { $script:ActiveProc.Dispose() } catch { }
        $script:ActiveProc = $null
        $script:ActiveStage = "idle"

        if ($stage -eq "build") {
            if ($exitCode -ne 0) {
                Append-UiLog "cargo build --release failed with exit code $exitCode."
                Set-UiComplete -Success $false -StatusText "Release build failed (exit code $exitCode)" -HintText "See details below for compiler output."
            }
            else {
                $binPath = Join-Path $paths.RepoRoot "target\release\wws.exe"
                Append-UiLog "Build succeeded: $binPath"
                Start-InstallElevationStep -ResolvedBinary $binPath
            }
        }
        elseif ($stage -eq "run") {
            # Give pipe one final drain pass so final STEP/ERR messages are captured.
            Start-Sleep -Milliseconds 60
            Poll-ProgressPipe
            $tail = ""
            while ($script:MsgQueue.TryDequeue([ref]$tail)) {
                if ($tail.StartsWith("ERR|")) {
                    $script:LastErrorMsg = $tail.Substring(4)
                    Append-UiLog "ERROR: $($script:LastErrorMsg)"
                }
                elseif ($tail.StartsWith("STEP|")) {
                    $parts = $tail.Split("|", 4)
                    if ($parts.Length -ge 3) { Append-UiLog $parts[2] }
                }
            }
            Stop-ProgressPipe

            if ($exitCode -eq 0) {
                if ($Mode -eq "Uninstall") {
                    Set-UiComplete -Success $true -StatusText "Uninstall complete" -HintText "Native Windows snapping has been restored."
                }
                elseif ($isUpdate) {
                    Set-UiComplete -Success $true -StatusText "Update complete — running in the background" -HintText "Use Win + Arrow keys or drag windows to screen edges."
                }
                else {
                    Set-UiComplete -Success $true -StatusText "Installation complete — running in the background" -HintText "Use Win + Arrow keys or drag windows to screen edges."
                }
            }
            else {
                $summary = if ($script:LastErrorMsg) { $script:LastErrorMsg } else { "Process exited with code $exitCode." }
                $titleErr = if ($Mode -eq "Uninstall") { "Uninstall finished with errors" } else { "Installation failed" }
                Set-UiComplete -Success $false -StatusText $titleErr -HintText $summary
            }
        }
    }
})

$form.Add_Shown({
    [WwsUiNative]::ApplyDarkTitleBar($form.Handle, (-not $isLight))
    $uiTimer.Start()
    if (-not $showChooser) {
        Start-Workflow
    }
})

$form.Add_FormClosed({
    $uiTimer.Stop()
    $uiTimer.Dispose()
    Stop-ProgressPipe
    if ($script:DownloadedStageDir -and (Test-Path -LiteralPath $script:DownloadedStageDir)) {
        Remove-Item -LiteralPath $script:DownloadedStageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
})

[void]$form.ShowDialog()
$form.Dispose()
