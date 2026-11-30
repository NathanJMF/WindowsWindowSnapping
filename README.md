# Windows Window Snapping (`wws`)

Ubuntu-style keyboard (`Win+Arrow`) and mouse window snapping with smooth DWM reveal animations for Windows 11/10, written in Rust using standard documented Win32/DWM APIs (plus Windows' `Explorer\Advanced` snap registry values and `PrintWindow` `PW_RENDERFULLCONTENT`) — **no undocumented DWM ordinals, no Explorer patching, and no DLL injection**.

## Quick Install, Update & Uninstall

### Install or update in place (one click / one command)

Re-running the installer automatically **updates an existing installation in place** (stops the running daemon, replaces the binaries atomically, refreshes the logon task and shortcuts, and restarts `wwsw.exe`).

- **From a GitHub Release (zero prerequisites):** download and extract `WindowsWindowSnapping-v*-win64.zip` from [Releases](https://github.com/NathanJMF/WindowsWindowSnapping/releases/latest) and double-click **`Install.vbs`** (shows a clean setup window where you can pick **Standard — no Admin** or **Full — also snap Admin apps**, with no CMD/PowerShell windows).
- **From a local clone:** double-click **`Install.vbs`** (builds locally if Rust is installed, or downloads the latest prebuilt release automatically if not; CLI options live in `installer\install.cmd` / `installer\install.ps1`, e.g. `.\installer\install.cmd -Standard`).
- **From any Windows PC (one-line PowerShell):**
  ```powershell
  irm https://raw.githubusercontent.com/NathanJMF/WindowsWindowSnapping/main/installer/web-install.ps1 | iex
  ```

What the installer does automatically:
1. Lets you choose between **Standard install** (no UAC prompt, installs to `%LOCALAPPDATA%\WindowsWindowSnapping`, gives all regular apps Ubuntu snapping while automatically keeping regular Windows snapping for elevated Admin windows) and **Full install (Admin)** (one-time UAC prompt, installs to `%ProgramFiles%\WindowsWindowSnapping`, gives elevated apps like Task Manager and Admin terminals Ubuntu snapping too without UAC prompts at sign-in).
2. Builds standalone zero-dependency `wws.exe` + zero-console `wwsw.exe` (skipping the build if binaries are already up to date, or downloading the latest GitHub Release automatically when Rust is not installed or when run via `web-install.ps1`).
3. Installs `wws.exe`, `wwsw.exe`, and a self-contained uninstaller into `%LOCALAPPDATA%\WindowsWindowSnapping` (Standard) or `%ProgramFiles%\WindowsWindowSnapping` (Full/Admin, keeping elevated binaries out of user-writable folders). Per-user settings backups always live in `%LOCALAPPDATA%\WindowsWindowSnapping\saved-settings.json`.
4. Registers:
   - Logon scheduled task (`WindowsWindowSnapping` → silent `wwsw.exe run`)
   - **Windows Settings → Apps → Installed Apps** entry (`Windows Window Snapping`)
   - Start Menu shortcuts (`Windows Window Snapping` & `Uninstall Windows Window Snapping`)
   - User `PATH` entry (so `wws status` / `wws stop` work in any terminal)
5. Starts `wwsw.exe` immediately, verifies it is running, and disables Windows' built-in snapping, top Snap Bar drop-down, Snap Layouts flyout, and Snap Assist (backing up your original values first).

### Uninstall (reverts everything cleanly)

Pick whichever is easiest — all three run the exact same clean teardown:
- **Windows Settings → Apps → Installed Apps → Windows Window Snapping → Uninstall**
- **Start Menu → Windows Window Snapping → Uninstall Windows Window Snapping**
- Double-click **`Uninstall.vbs`** (zero-console GUI) or run `.\installer\uninstall.cmd` / `.\installer\uninstall.ps1`

What the uninstaller does automatically:
1. Auto-detects the install directory and auto-elevates via UAC if needed to stop an elevated daemon, remove its logon task, and delete Program Files binaries.
2. Gracefully stops `wwsw.exe` / `wws.exe` and restores all snapped window corners and original Windows native snap settings (`SPI_SETWINARRANGING`, `SPI_SETDOCKMOVING`, `SPI_SETSNAPSIZING`, and `Explorer\Advanced` keys).
3. Removes the logon scheduled task, Start Menu shortcuts, Windows Settings → Apps entry, User `PATH` entry, binaries, and install directory (including self-cleanup when launched from Settings → Apps).

---

## Highlights

- **Ubuntu-style `Win+Arrow` keyboard snapping** (full specification in [RULES.md](RULES.md)):
  - First press snaps to a half (`Win+Left/Right/Up/Down`).
  - Perpendicular arrows combine into quarters in either order (`Up` then `Left` = `Left` then `Up`).
  - Pressing the opposite arrow from a half goes **full (maximize)** first, then opposite half without crossing monitors; from a quarter, removes only that axis's split first.
  - Quarters always expand to a half along the pressed edge before crossing monitors (even when no neighboring monitor exists).
  - Purely geometric multi-monitor adjacency (mixed resolutions, Per-Monitor V2 DPI, negative virtual coordinates, no wrap).
  - `Win+Down` never minimizes; `Win+Up` twice at the top outer edge maximizes locally.
  - `Win+Shift+Arrow` is left untouched for Windows' native monitor jump.
- **Ubuntu-style mouse snapping (full, all 4 halves, all 4 quarters)**:
  - Top edge middle third = Full (maximize); left/right top-edge bands outside the middle third = **Top half**; Left/Right/Bottom edges = halves; 4 corners = quarters; interior = none.
  - Translucent click-through frosted rounded preview overlay that never steals focus.
  - Shared-edge dwell filtering so casually dragging across monitors never false-triggers.
  - Drag-from-maximize and drag-out untiling restore pre-snap `untiled_rect` anchored proportionally under the cursor.
  - Mouse snapping resets a window's keyboard snap sequence per `RULES.md`.
- **Smooth DWM reveal animations & 0 px edge alignment**:
  - Asks the target window **once** for its final geometry (never per-frame `SetWindowPos`), paced to `DwmFlush()` along per-axis `EasedPath` curves with `Handover` crossfade and automatic Tier-2 zero-mutation / Instant fallbacks.
  - Compensates for Windows 11's `DWMWA_VISIBLE_FRAME_BORDER_THICKNESS` (clamped on shared inter-monitor borders) and applies reversible `DWMWCP_DONOTROUND` corner squaring while snapped for 0 px edge/seam gaps.
  - Bulletproof RAII cleanup so no window is ever left hidden, stuck with `DWMWA_TRANSITIONS_FORCEDISABLED`, or covered by an orphaned overlay.
- **Crash-safe Windows snap disabling**:
  - Persists original SPI and `Explorer\Advanced` snap settings to `%LOCALAPPDATA%\WindowsWindowSnapping\saved-settings.json` **before** changing anything, restores cleanly on exit/Ctrl+C/logoff, and supports explicit post-crash recovery (`wws restore-settings`).

## Build & Test

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

## CLI Usage

```powershell
# Run the snapping daemon (keyboard + mouse snapping; also default when launched with no arguments)
wws run          # console CLI
wwsw.exe run     # zero-console background daemon (used by logon task)

# Gracefully stop any running wws/wwsw instance (restores corners & Windows snap settings)
wws stop

# Run with structured debug telemetry, safe animation, or optional SPI_SETWINARRANGING opt-out
wws run --debug-log C:\temp\wws.jsonl
wws run --debug-stderr
wws run --no-animate
wws run --safe-animation
wws run --keep-win-arranging  # keep Windows SPI_SETWINARRANGING enabled (disabled by default)
wws run --no-mouse-snap

# Register / remove logon scheduled task directly
wws install
wws install --elevated  # requires binary installed under %ProgramFiles% and an Admin terminal
wws uninstall

# Inspect status (elevation, logon task, backup, snap settings, monitors)
wws status

# Restore backed-up Windows native snap settings manually (e.g. after a hard crash; daemon must be stopped)
wws restore-settings
```

## Script Options

```powershell
.\installer\install.ps1                   # default: smart build + UAC elevated install/update in Program Files + Apps entry + Start Menu + PATH + start now
.\installer\install.ps1 -Standard         # non-elevated per-user install in LocalAppData (no UAC prompt)
.\installer\install.ps1 -NoStart          # install without starting immediately
.\installer\install.ps1 -ForceBuild       # always run cargo build --release
.\installer\uninstall.ps1                 # auto-elevates if needed, restores settings, removes everything cleanly
.\installer\uninstall.ps1 -KeepConfig     # keep any extra files in install directory
```

## Debug Log Analysis

Summarize `TRACE` / `FRAME` JSONL logs captured via `wws run --debug-log <path>`:

```powershell
python tools\analyze-logs.py C:\temp\wws.jsonl
python tools\analyze-logs.py --json C:\temp\wws.jsonl
```

## License

MIT — see [LICENSE](LICENSE).
