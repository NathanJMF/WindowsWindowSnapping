# Windows Window Snapping (`wws`)

Ubuntu-style keyboard (`Win+Arrow`) and 9-zone mouse window snapping with smooth DWM reveal animations for Windows 11/10, written in Rust using **exclusively documented, update-safe Win32/DWM APIs** (no undocumented DWM ordinals, no Explorer patching, no DLL injection).

## Highlights

- **Ubuntu-style `Win+Arrow` keyboard snapping** (full specification in [RULES.md](RULES.md)):
  - First press snaps to a half (`Win+Left/Right/Up/Down`).
  - Perpendicular arrows combine into quarters in either order (`Up` then `Left` = `Left` then `Up`).
  - Pressing the opposite arrow from a half goes **full (maximize)** first, then opposite half without crossing monitors; from a quarter, removes only that axis's split first.
  - Quarters always expand to a half along the pressed edge before crossing monitors (even when no neighboring monitor exists).
  - Purely geometric multi-monitor adjacency (mixed resolutions, Per-Monitor V2 DPI, negative virtual coordinates, no wrap).
  - `Win+Down` never minimizes; `Win+Up` twice at the top outer edge maximizes locally.
  - `Win+Shift+Arrow` is left untouched for Windows' native monitor jump.
- **9-zone Ubuntu-style mouse snapping**:
  - Top edge (middle) = Full (maximize), Left/Right/Bottom edges = halves, 4 corners = quarters, interior = none.
  - Translucent click-through rounded preview overlay that never steals focus.
  - Shared-edge dwell filtering so casually dragging across monitors never false-triggers.
  - Drag-out untiling restores pre-snap `untiled_rect` anchored proportionally under the cursor.
  - Mouse snapping resets a window's keyboard snap sequence per `RULES.md`.
- **Smooth DWM reveal animations**:
  - Asks the target window **once** for its final geometry (never per-frame `SetWindowPos`), paced to `DwmFlush()` along per-axis `EasedPath` curves with `Handover` crossfade and automatic Tier-2 zero-mutation / Instant fallbacks.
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
# Run the snapping daemon (keyboard + 9-zone mouse snapping; also default when launched with no arguments)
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

# Register / remove logon scheduled task (prefers sibling wwsw.exe for zero-console startup; use --elevated to snap Admin windows like Task Manager)
wws install
wws install --elevated
wws uninstall

# Inspect status (elevation, logon task, backup, snap settings, monitors)
wws status

# Restore backed-up Windows native snap settings manually (e.g. after a hard crash)
wws restore-settings
```

Or use the helper scripts in `scripts/`:

```powershell
.\scripts\install.ps1              # build, copy to %LOCALAPPDATA%\WindowsWindowSnapping, register logon task
.\scripts\install.ps1 -Elevated -StartNow
.\scripts\uninstall.ps1            # stop wws, restore settings, remove task & binary
```

## Hyper-V Windows 11 VM Test Workflow

1. Create and boot an isolated Gen 2 Windows 11 VM (with Secure Boot, vTPM, and Guest Service Interface):
   ```powershell
   .\scripts\vm\create-win11-vm.ps1 -IsoPath "C:\path\to\Win11.iso"
   ```
2. Complete Windows Setup / OOBE via `vmconnect.exe localhost WWS-Test`.
3. Push `target\release\wws.exe` into the VM via `Copy-VMFile` and run automated verification checks (CLI status, SPI/registry disable & restore round-trip, optional elevated logon task check, interactive snapping smoke test, and `TRACE`/`FRAME` log collection):
   ```powershell
   .\scripts\vm\run-vm-tests.ps1 -VmName "WWS-Test" -TestElevatedTask
   ```

## Debug Log Analysis

Summarize `TRACE` / `FRAME` JSONL logs captured via `wws run --debug-log <path>`:

```powershell
python tools\analyze-logs.py C:\temp\wws.jsonl
python tools\analyze-logs.py --json C:\temp\wws.jsonl
```

Reports per-app snap count, motion duration, handover timing, fade length, frame gap p50/p90/max (worst gap), frame handler cost in microseconds, animation tier breakdown, cancellations, and errors.
