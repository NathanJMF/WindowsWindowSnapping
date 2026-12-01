//! Shared CLI and runtime event loop used by both `wws.exe` (console CLI)
//! and `wwsw.exe` (zero-console Windows subsystem background daemon).
//!
//! Commands:
//! - `wws run [--debug-log <path>] [--debug-stderr] [--no-animate] [--safe-animation] [--keep-win-arranging] [--full-disable-snap] [--no-mouse-snap]`
//! - `wws stop`
//! - `wws install [--elevated]`
//! - `wws uninstall`
//! - `wws restore-settings`
//! - `wws status`

use std::collections::{HashMap, VecDeque};
use std::env;
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    GetLastError, BOOL, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
    CTRL_SHUTDOWN_EVENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowExW, GetMessageW,
    IsWindow, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, TranslateMessage, MSG,
    PM_REMOVE, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION,
    WM_QUIT, WNDCLASSW, WS_OVERLAPPED,
};

use crate::animator::reveal::restore_all_concealed_windows_nonblocking;
use crate::animator::{os_animations_enabled, AnimationConfig, Animator, DEFAULT_BASE_DURATION_MS};
use crate::core::engine::{rectangle, step, Direction, Layout, FULL};
use crate::core::geometry::{same_frame, Rect, DEFAULT_TOLERANCE};
use crate::core::monitor::{find_neighbor, MonitorRect};
use crate::core::trace::Tracer;
use crate::mouse::{
    hwnd_from_raw, hwnd_to_raw, MouseConfig, MouseController, MouseEvent, MouseSnapHandler,
    MouseSnapRequest,
};
use crate::win32::{
    catch_ffi_unwind, default_backup_path, enable_per_monitor_dpi_v2, enumerate_monitors,
    foreground_window, has_saved_backup, install_logon_task, is_elevated,
    is_foreground_elevated_inaccessible, is_logon_task_installed, is_maximized, is_resizable,
    is_snappable, is_valid_window, lock_or_recover, monitor_index_for_window, normal_rect,
    place_window_with_restore, read_current_snap_settings, restore_all_window_corners,
    restore_saved_settings, restore_window_corners, to_wide_null, uninstall_logon_task,
    visible_rect, window_class_name, ElevatedSnapPassthrough, KeyboardHook, OwnedHandle,
    SettingsGuard, SnapCommand, DEFAULT_FULL_DISABLE_SNAP,
};

/// Named per-session mutex ensuring at most one `wws`/`wwsw` daemon runs per
/// interactive Windows session (and preventing `restore-settings` from racing
/// against an active daemon).
const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\WindowsWindowSnapping_SingleInstance";

/// Outcome of attempting to acquire the single-instance daemon mutex.
enum SingleInstanceAcquire {
    Acquired(SingleInstanceGuard),
    AlreadyRunning { elevated: bool },
}

/// RAII wrapper around the named single-instance Win32 mutex handle.
struct SingleInstanceGuard(#[allow(dead_code)] OwnedHandle);

impl SingleInstanceGuard {
    fn try_acquire() -> Result<SingleInstanceAcquire, String> {
        Self::try_acquire_named(SINGLE_INSTANCE_MUTEX_NAME)
    }

    fn try_acquire_named(name: &str) -> Result<SingleInstanceAcquire, String> {
        let wide = to_wide_null(name);
        // SAFETY: `wide` is NUL-terminated UTF-16; returned handle is owned and
        // immediately wrapped in `OwnedHandle`.
        match unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) } {
            Ok(handle) => {
                let owned = OwnedHandle(handle);
                // SAFETY: `GetLastError` immediately inspects whether `CreateMutexW`
                // opened an existing named mutex.
                let last_err = unsafe { GetLastError() };
                if last_err == ERROR_ALREADY_EXISTS {
                    drop(owned);
                    Ok(SingleInstanceAcquire::AlreadyRunning { elevated: false })
                } else {
                    Ok(SingleInstanceAcquire::Acquired(Self(owned)))
                }
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                // An elevated instance in this session owns the mutex with a
                // higher-integrity DACL, which denies access to non-elevated callers.
                Ok(SingleInstanceAcquire::AlreadyRunning { elevated: true })
            }
            Err(e) => Err(format!("CreateMutexW({name}) failed: {e}")),
        }
    }
}

/// Direct `MouseSnapHandler` sending `MouseEvent` into the unified `LoopEvent`
/// channel (eliminates an extra forwarder thread and channel hop).
struct LoopMouseHandler {
    tx: mpsc::Sender<LoopEvent>,
}

impl MouseSnapHandler for LoopMouseHandler {
    fn on_snap(&mut self, request: MouseSnapRequest) {
        let _ = self.tx.send(LoopEvent::Mouse(MouseEvent::Snap(request)));
    }

    fn on_drag_started(&mut self, hwnd: HWND) {
        let _ = self.tx.send(LoopEvent::Mouse(MouseEvent::DragStarted {
            hwnd: hwnd.0 as isize,
        }));
    }

    fn on_resized(&mut self, hwnd: HWND) {
        let _ = self.tx.send(LoopEvent::Mouse(MouseEvent::Resized {
            hwnd: hwnd.0 as isize,
        }));
    }

    fn on_untiled(&mut self, hwnd: HWND, restored_rect: Rect) {
        let _ = self.tx.send(LoopEvent::Mouse(MouseEvent::Untiled {
            hwnd: hwnd.0 as isize,
            restored_rect,
        }));
    }

    fn on_window_destroyed(&mut self, hwnd: HWND) {
        let _ = self.tx.send(LoopEvent::Mouse(MouseEvent::WindowDestroyed {
            hwnd: hwnd.0 as isize,
        }));
    }
}

/// Appends a diagnostic message to `%LOCALAPPDATA%\WindowsWindowSnapping\crash.log`
/// so fatal errors or panics in the console-less `wwsw.exe` binary leave an
/// inspectable record.
fn log_fallback_error(message: &str) {
    let Some(local_app_data) = env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = PathBuf::from(local_app_data).join("WindowsWindowSnapping");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("crash.log");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{ts}] wws: {message}");
    }
}

fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // If this panic is already being caught at a Win32 hook/window-proc
            // FFI boundary (`catch_ffi_unwind`), avoid slow file I/O, cross-process
            // Win32 calls, or shutting down the daemon inside the hook callback.
            if crate::win32::is_in_ffi_catch() {
                return;
            }
            let thread_name = thread::current().name().unwrap_or("<unnamed>").to_string();
            log_fallback_error(&format!("panic on thread '{thread_name}': {info}"));
            // Throwaway animation worker threads unwind their own RAII guards
            // (`ConcealGuard`, `OverlayWindow`, `ActiveSlotGuard`) cleanly without
            // revealing other concurrent animations or tearing down the daemon.
            // For main/core daemon thread panics, restore all concealed windows
            // non-blockingly and trigger graceful shutdown so `SettingsGuard`
            // restores Windows native snap settings.
            if !thread_name.starts_with("wws-anim-") {
                restore_all_concealed_windows_nonblocking();
                request_shutdown_nonblocking();
            }
            prev(info);
        }));
    });
}

/// Window class name for the hidden top-level shutdown/control window created
/// while `wws`/`wwsw` is running.
///
/// External callers (e.g. `wws stop`, `uninstall.ps1`) can locate this window
/// via `FindWindowW("WindowsWindowSnappingControl", NULL)` and post `WM_CLOSE`
/// to trigger a graceful shutdown that restores snapped window corners and
/// original Windows snap settings.
pub const CONTROL_WINDOW_CLASS: &str = "WindowsWindowSnappingControl";

/// Private message posted by [`ControlWindowGuard::stop`] after full runtime
/// teardown has finished, destroying the control window so `wws stop` only
/// observes `!IsWindow(hwnd)` once corners and Windows settings are restored.
const WM_CTRL_DESTROY: u32 = WM_APP + 1;

/// Maximum queued arrow presses folded into one keyboard snap transition.
const MAX_QUEUED: usize = 3;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static CLEANUP_COMPLETED: AtomicBool = AtomicBool::new(false);
static IS_SESSION_ENDING: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_TX: Mutex<Option<mpsc::Sender<LoopEvent>>> = Mutex::new(None);

#[derive(Debug, Clone)]
enum Command {
    Run(RunOptions),
    Stop,
    Install { elevated: bool },
    Uninstall,
    RestoreSettings,
    Status,
    Help,
    Version,
}

#[derive(Debug, Clone)]
struct RunOptions {
    debug_log: Option<PathBuf>,
    debug_stderr: bool,
    no_animate: bool,
    safe_animation: bool,
    full_disable_snap: bool,
    no_mouse_snap: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            debug_log: None,
            debug_stderr: false,
            no_animate: false,
            safe_animation: false,
            full_disable_snap: DEFAULT_FULL_DISABLE_SNAP,
            no_mouse_snap: false,
        }
    }
}

#[derive(Debug)]
enum LoopEvent {
    Key(SnapCommand),
    Mouse(MouseEvent),
    Shutdown,
}

#[derive(Debug, Clone, Copy)]
struct WindowState {
    layout: Layout,
    monitor_id: isize,
    /// Target work-area slot rectangle (`rectangle(layout, work_area)`).
    rect: Rect,
    /// Actual confirmed visible frame (may differ from `rect` when min-size clamped).
    frame: Rect,
    /// Original pre-snap floating visible rect (preserved across multi-step snaps
    /// so maximizing via `Win+Up` twice restores `rcNormalPosition` to this rect).
    untiled_rect: Option<Rect>,
    /// Monotonic per-snap generation so stale async placement results never overwrite newer state.
    generation: u64,
}

/// Shared process entrypoint for `wws.exe` and `wwsw.exe`.
pub fn main_entry() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = match parse_args(&args) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}\n");
            print_usage();
            return ExitCode::from(2);
        }
    };

    let result = match cmd {
        Command::Help => {
            print_usage();
            Ok(())
        }
        Command::Version => {
            println!("wws {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Status => cmd_status(),
        Command::Stop => cmd_stop(),
        Command::Install { elevated } => cmd_install(elevated),
        Command::Uninstall => cmd_uninstall(),
        Command::RestoreSettings => cmd_restore_settings(),
        Command::Run(opts) => cmd_run(&opts),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log_fallback_error(&err);
            eprintln!("wws: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Run(RunOptions::default()));
    }
    match args[0].as_str() {
        "help" | "--help" | "-h" => Ok(Command::Help),
        "--version" | "-V" => Ok(Command::Version),
        "status" => {
            if args.len() > 1 {
                return Err(format!("unexpected argument for `status`: {}", args[1]));
            }
            Ok(Command::Status)
        }
        "stop" => {
            if args.len() > 1 {
                return Err(format!("unexpected argument for `stop`: {}", args[1]));
            }
            Ok(Command::Stop)
        }
        "uninstall" => {
            if args.len() > 1 {
                return Err(format!("unexpected argument for `uninstall`: {}", args[1]));
            }
            Ok(Command::Uninstall)
        }
        "restore-settings" => {
            if args.len() > 1 {
                return Err(format!(
                    "unexpected argument for `restore-settings`: {}",
                    args[1]
                ));
            }
            Ok(Command::RestoreSettings)
        }
        "install" => {
            let mut elevated = false;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--elevated" => elevated = true,
                    other => return Err(format!("unknown flag for `install`: {other}")),
                }
            }
            Ok(Command::Install { elevated })
        }
        "run" => parse_run_flags(&args[1..]).map(Command::Run),
        first if first.starts_with('-') => parse_run_flags(args).map(Command::Run),
        other => Err(format!("unknown subcommand `{other}`")),
    }
}

fn parse_run_flags(args: &[String]) -> Result<RunOptions, String> {
    let mut opts = RunOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--debug-log" => {
                i += 1;
                let Some(path) = args.get(i) else {
                    return Err("--debug-log requires a file path".to_string());
                };
                opts.debug_log = Some(PathBuf::from(path));
            }
            "--debug-stderr" => opts.debug_stderr = true,
            "--no-animate" => opts.no_animate = true,
            "--safe-animation" => opts.safe_animation = true,
            "--full-disable-snap" => opts.full_disable_snap = true,
            "--keep-win-arranging" => opts.full_disable_snap = false,
            "--no-mouse-snap" => opts.no_mouse_snap = true,
            other => return Err(format!("unknown flag for `run`: {other}")),
        }
        i += 1;
    }
    Ok(opts)
}

fn print_usage() {
    println!(
        "\
wws {version} - Ubuntu-style keyboard and mouse window snapping for Windows

USAGE:
    wws <COMMAND> [OPTIONS]

COMMANDS:
    run [OPTIONS]        Start the keyboard & mouse snapping daemon (default)
    stop                 Gracefully stop any running wws/wwsw instance
    install [--elevated] Register a logon scheduled task (uses sibling wwsw.exe if present)
    uninstall            Remove the logon scheduled task
    restore-settings     Restore backed-up Windows native snap settings
    status               Print elevation, settings, animation, and monitor status
    help                 Show this help message

RUN OPTIONS:
    --debug-log <PATH>     Append structured TRACE/FRAME JSONL telemetry to PATH
    --debug-stderr         Write structured TRACE/FRAME JSONL telemetry to stderr
    --no-animate           Disable custom snap reveal animations
    --safe-animation       Force Tier-2 zero-mutation snapshot animation
    --keep-win-arranging   Keep Windows SPI_SETWINARRANGING enabled (disables full-snap override)
    --full-disable-snap    Disable SPI_SETWINARRANGING (default; kept as alias)
    --no-mouse-snap        Disable custom mouse snapping controller",
        version = env!("CARGO_PKG_VERSION")
    );
}

/// Prefer sibling `wwsw.exe` (zero-console Windows subsystem binary) next to
/// `current_exe` when registering the logon task, falling back to `current_exe`.
pub fn resolve_logon_task_exe(current_exe: &Path) -> PathBuf {
    if let Some(dir) = current_exe.parent() {
        let sibling = dir.join("wwsw.exe");
        if sibling.is_file() {
            return sibling;
        }
    }
    current_exe.to_path_buf()
}

fn find_control_windows() -> Vec<HWND> {
    let class_w = to_wide_null(CONTROL_WINDOW_CLASS);
    let mut found = Vec::new();
    let mut after = HWND::default();
    loop {
        // SAFETY: `class_w` is NUL-terminated UTF-16; `FindWindowExW` safely enumerates
        // top-level windows matching our control window class.
        let next = unsafe {
            FindWindowExW(
                HWND::default(),
                after,
                PCWSTR(class_w.as_ptr()),
                PCWSTR::null(),
            )
        };
        let Ok(hwnd) = next else {
            break;
        };
        if hwnd.0.is_null() {
            break;
        }
        found.push(hwnd);
        after = hwnd;
    }
    found
}

fn cmd_stop() -> Result<(), String> {
    let windows = find_control_windows();
    if windows.is_empty() {
        println!("wws: no running instance found");
        return Ok(());
    }

    let mut access_denied = 0usize;
    let mut posted = Vec::with_capacity(windows.len());
    for &hwnd in &windows {
        // SAFETY: Posting `WM_CLOSE` to our discovered control window requests clean exit.
        match unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) } {
            Ok(()) => posted.push(hwnd),
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                access_denied += 1;
            }
            Err(_) => {
                posted.push(hwnd);
            }
        }
    }

    if !posted.is_empty() {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            // SAFETY: `IsWindow` safely polls whether each control HWND is still alive.
            let any_alive = posted.iter().any(|&h| unsafe { IsWindow(h).as_bool() });
            if !any_alive {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    if access_denied > 0 {
        return Err(format!(
            "access denied stopping {access_denied} running instance(s): they are running elevated; re-run `wws stop` from an Administrator terminal"
        ));
    }

    // SAFETY: `IsWindow` safely counts any remaining live control windows.
    let remaining = windows
        .iter()
        .filter(|&&h| unsafe { IsWindow(h).as_bool() })
        .count();
    if remaining == 0 {
        println!(
            "wws: gracefully stopped {} running instance(s)",
            windows.len()
        );
        Ok(())
    } else {
        Err(format!(
            "sent WM_CLOSE to {} instance(s), but {} did not exit within 3s (may be elevated)",
            windows.len(),
            remaining
        ))
    }
}

fn cmd_status() -> Result<(), String> {
    let _ = enable_per_monitor_dpi_v2();
    let elevated = is_elevated();
    let task_installed = is_logon_task_installed();
    let running_instances = find_control_windows().len();
    let backup_exists = has_saved_backup();
    let backup_path = default_backup_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("<error: {e}>"));
    let snap = read_current_snap_settings();
    let os_anim = os_animations_enabled();
    let monitors = enumerate_monitors();

    println!("wws version        : {}", env!("CARGO_PKG_VERSION"));
    println!("elevated           : {elevated}");
    println!("running instances  : {running_instances}");
    println!("logon task         : {task_installed}");
    println!("settings backup    : {backup_exists} ({backup_path})");
    println!("os animations      : {os_anim}");
    println!(
        "windows snap state : dock_moving={:?}, snap_sizing={:?}, win_arranging={:?}",
        snap.dock_moving, snap.snap_sizing, snap.win_arranging
    );
    println!("monitors ({}):", monitors.len());
    for (idx, m) in monitors.iter().enumerate() {
        println!(
            "  [{idx}] id={} primary={} dpi={} bounds=({}, {}, {}x{}) work_area=({}, {}, {}x{})",
            m.id,
            m.primary,
            m.scale_dpi,
            m.bounds.x,
            m.bounds.y,
            m.bounds.width,
            m.bounds.height,
            m.work_area.x,
            m.work_area.y,
            m.work_area.width,
            m.work_area.height
        );
    }
    Ok(())
}

fn cmd_install(elevated: bool) -> Result<(), String> {
    let exe = env::current_exe().map_err(|e| format!("failed to locate wws executable: {e}"))?;
    let target_exe = resolve_logon_task_exe(&exe);
    install_logon_task(&target_exe, elevated)?;
    println!(
        "wws: installed logon task for {} (elevated={elevated})",
        target_exe.display()
    );
    Ok(())
}

fn cmd_uninstall() -> Result<(), String> {
    uninstall_logon_task()?;
    println!("wws: uninstalled logon task");
    Ok(())
}

fn cmd_restore_settings() -> Result<(), String> {
    // Refuse to restore settings while a daemon is active (holding the mutex
    // also prevents a daemon from starting concurrently during restoration).
    let _instance_guard = match SingleInstanceGuard::try_acquire()? {
        SingleInstanceAcquire::Acquired(guard) => {
            if !find_control_windows().is_empty() {
                return Err(
                    "a wws/wwsw instance is currently running; run `wws stop` before restoring settings"
                        .to_string(),
                );
            }
            guard
        }
        SingleInstanceAcquire::AlreadyRunning { elevated } => {
            let hint = if elevated {
                "run `wws stop` from an Administrator terminal first"
            } else {
                "run `wws stop` first"
            };
            return Err(format!(
                "cannot restore settings while a wws/wwsw daemon is running ({hint})"
            ));
        }
    };

    let restored = restore_saved_settings()?;
    if restored {
        println!("wws: restored original Windows snap settings and cleared backup");
    } else {
        println!("wws: no saved settings backup found (nothing to restore)");
    }
    Ok(())
}

fn request_shutdown_nonblocking() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    if let Ok(guard) = SHUTDOWN_TX.try_lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(LoopEvent::Shutdown);
        }
    }
}

fn request_shutdown(wait_for_cleanup: bool, session_ending: bool, pump_messages: bool) {
    if session_ending {
        IS_SESSION_ENDING.store(true, Ordering::SeqCst);
    }
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    if let Some(tx) = lock_or_recover(&SHUTDOWN_TX).as_ref() {
        let _ = tx.send(LoopEvent::Shutdown);
    }
    if wait_for_cleanup {
        for _ in 0..200 {
            if CLEANUP_COMPLETED.load(Ordering::SeqCst) {
                break;
            }
            if pump_messages {
                let mut msg = MSG::default();
                // SAFETY: Draining thread messages during `WM_ENDSESSION` with valid stack `MSG`.
                unsafe {
                    while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            PostQuitMessage(msg.wParam.0 as i32);
                            break;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    catch_ffi_unwind(BOOL(0), || match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            let session_ending = matches!(ctrl_type, CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT);
            let wait = matches!(
                ctrl_type,
                CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
            );
            request_shutdown(wait, session_ending, false);
            BOOL(1)
        }
        _ => BOOL(0),
    })
}

fn install_ctrl_handler(tx: mpsc::Sender<LoopEvent>) {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    CLEANUP_COMPLETED.store(false, Ordering::SeqCst);
    IS_SESSION_ENDING.store(false, Ordering::SeqCst);
    *lock_or_recover(&SHUTDOWN_TX) = Some(tx);
    // SAFETY: Registers `console_ctrl_handler` with `SetConsoleCtrlHandler`.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
}

fn clear_ctrl_handler() {
    CLEANUP_COMPLETED.store(true, Ordering::SeqCst);
    *lock_or_recover(&SHUTDOWN_TX) = None;
}

unsafe extern "system" fn control_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_ffi_unwind(LRESULT(0), || match msg {
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                request_shutdown(true, true, true);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Signal the event loop to tear down cleanly, leaving the control
            // window alive until `ControlWindowGuard::stop()` posts `WM_CTRL_DESTROY`
            // after all cleanup (animations, corners, Windows snap settings) finishes.
            request_shutdown(false, false, false);
            LRESULT(0)
        }
        WM_CTRL_DESTROY => {
            // SAFETY: `hwnd` is our owned control window receiving `WM_CTRL_DESTROY`.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Posts `WM_QUIT` to terminate `wws-ctrl-wnd`'s message loop.
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: Standard fallback window procedure for unhandled messages.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    })
}

/// Hidden top-level Win32 message window (`WindowsWindowSnappingControl`) that
/// receives `WM_QUERYENDSESSION`, `WM_ENDSESSION`, and `WM_CLOSE` (from
/// `wws stop` or `uninstall.ps1`), ensuring clean teardown even in the
/// zero-console `wwsw.exe` binary.
struct ControlWindowGuard {
    hwnd_raw: isize,
    handle: Option<JoinHandle<()>>,
}

impl ControlWindowGuard {
    fn start() -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
        let handle = thread::Builder::new()
            .name("wws-ctrl-wnd".to_string())
            .spawn(move || {
                let class_w = to_wide_null(CONTROL_WINDOW_CLASS);
                let title_w = to_wide_null("WindowsWindowSnapping");
                // SAFETY: `GetModuleHandleW(None)` retrieves the current process HMODULE.
                let hinstance = unsafe { GetModuleHandleW(None).unwrap_or_default() };

                let wc = WNDCLASSW {
                    lpfnWndProc: Some(control_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_w.as_ptr()),
                    ..Default::default()
                };
                // SAFETY: Registers our control window class using NUL-terminated UTF-16 name.
                unsafe {
                    let _ = RegisterClassW(&wc);
                }

                // Top-level hidden WS_OVERLAPPED window (not HWND_MESSAGE) so
                // Windows delivers WM_QUERYENDSESSION / WM_ENDSESSION on logoff/shutdown.
                // SAFETY: Creates our thread-owned hidden control window; destroyed on `WM_CTRL_DESTROY`.
                let hwnd = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(class_w.as_ptr()),
                        PCWSTR(title_w.as_ptr()),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        HWND::default(),
                        None,
                        hinstance,
                        None,
                    )
                };

                let Ok(hwnd) = hwnd else {
                    let _ = ready_tx.send(Err("CreateWindowExW failed for control window".into()));
                    return;
                };
                let _ = ready_tx.send(Ok(hwnd.0 as isize));

                let mut msg = MSG::default();
                // Explicitly handle `0` (WM_QUIT) and `-1` (Win32 error) so a
                // `GetMessageW` error can never spin infinitely.
                loop {
                    // SAFETY: Standard blocking Win32 thread message loop with stack `MSG`.
                    let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .map_err(|e| format!("failed to spawn control window thread: {e}"))?;

        let hwnd_raw = match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(raw)) => raw,
            Ok(Err(err)) => {
                let _ = handle.join();
                return Err(err);
            }
            Err(_) => {
                let _ = handle.join();
                return Err("timed out starting control window thread".to_string());
            }
        };

        Ok(Self {
            hwnd_raw,
            handle: Some(handle),
        })
    }

    fn stop(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: Checking window liveness and posting `WM_CTRL_DESTROY` to our owned window.
            if unsafe { IsWindow(hwnd).as_bool() } {
                // SAFETY: Posts `WM_CTRL_DESTROY` to close our control window cleanly.
                let _ = unsafe { PostMessageW(hwnd, WM_CTRL_DESTROY, WPARAM(0), LPARAM(0)) };
            }
            self.hwnd_raw = 0;
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ControlWindowGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_tracer(opts: &RunOptions) -> Result<Arc<Tracer>, String> {
    if let Some(ref path) = opts.debug_log {
        let tracer = Tracer::to_file(path)
            .map_err(|e| format!("failed to open debug log {}: {e}", path.display()))?;
        Ok(Arc::new(tracer))
    } else if opts.debug_stderr {
        Ok(Arc::new(Tracer::to_stderr(true)))
    } else {
        Ok(Arc::new(Tracer::disabled()))
    }
}

fn cmd_run(opts: &RunOptions) -> Result<(), String> {
    let instance_guard = match SingleInstanceGuard::try_acquire()? {
        SingleInstanceAcquire::Acquired(guard) => guard,
        SingleInstanceAcquire::AlreadyRunning { .. } => {
            println!("wws: another instance is already running");
            return Ok(());
        }
    };

    install_panic_hook();
    enable_per_monitor_dpi_v2()?;
    let tracer = build_tracer(opts)?;
    let (event_tx, event_rx) = mpsc::channel::<LoopEvent>();
    install_ctrl_handler(event_tx.clone());

    let run_result = run_event_loop(opts, &tracer, event_tx, &event_rx, instance_guard);
    tracer.flush();
    clear_ctrl_handler();
    run_result
}

fn run_event_loop(
    opts: &RunOptions,
    tracer: &Arc<Tracer>,
    event_tx: mpsc::Sender<LoopEvent>,
    event_rx: &mpsc::Receiver<LoopEvent>,
    instance_guard: SingleInstanceGuard,
) -> Result<(), String> {
    // 1. Disable Windows native snap overlays/flyouts with crash-safe RAII restore.
    let mut settings_guard = SettingsGuard::apply(opts.full_disable_snap)?;
    // 1b. On non-elevated installs, temporarily pass through regular Windows
    //     snapping whenever an elevated (Admin) window has focus.
    let mut elevated_passthrough =
        ElevatedSnapPassthrough::start(settings_guard.passthrough_flags(), Arc::clone(tracer));
    tracer.trace_with("startup", || {
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "elevated": is_elevated(),
            "elevatedSnapPassthrough": elevated_passthrough.is_some(),
            "noAnimate": opts.no_animate,
            "safeAnimation": opts.safe_animation,
            "fullDisableSnap": opts.full_disable_snap,
            "mouseSnap": !opts.no_mouse_snap,
            "osAnimations": os_animations_enabled(),
        })
    });

    // 2. Initialize reveal animator.
    let anim_config = AnimationConfig {
        base_duration_ms: if opts.no_animate {
            0.0
        } else {
            DEFAULT_BASE_DURATION_MS
        },
        safe_animation: opts.safe_animation,
    };
    let animator = Arc::new(Animator::new(anim_config, Arc::clone(tracer)));

    // 3. Start global WH_KEYBOARD_LL hook sending directly into the unified channel
    //    (no extra forwarder thread).
    let key_tx = event_tx.clone();
    let mut keyboard_hook = KeyboardHook::start_with(move |cmd| {
        let _ = key_tx.send(LoopEvent::Key(cmd));
    })?;

    // 4. Start custom mouse snapping controller sending directly into the unified
    //    channel (no extra forwarder thread).
    let mut mouse_controller = if opts.no_mouse_snap {
        None
    } else {
        let mouse_cfg = MouseConfig {
            enable_drag_from_maximize: opts.full_disable_snap,
            ..MouseConfig::default()
        };
        let ctrl = MouseController::start_with_handler(
            mouse_cfg,
            Arc::clone(tracer),
            LoopMouseHandler {
                tx: event_tx.clone(),
            },
        )?;
        Some(ctrl)
    };

    let states: Arc<Mutex<HashMap<isize, WindowState>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut next_gen: u64 = 1;
    let mut deferred: VecDeque<LoopEvent> = VecDeque::new();

    // 4b. Create the hidden control window ONLY after settings, keyboard hook,
    //     and mouse controller are fully initialized so `wws status` reporting
    //     `running instances : 1` guarantees the daemon is ready.
    let mut ctrl_window = ControlWindowGuard::start()?;

    println!(
        "wws: active (Win+Arrow keyboard snapping{}). Press Ctrl+C or run `wws stop` to exit and restore settings.",
        if opts.no_mouse_snap {
            ""
        } else {
            " + mouse snapping"
        }
    );
    tracer.flush();

    // 5. Unified event loop (pure blocking `recv()` => 0 idle CPU wakeups/sec;
    //    every shutdown path sends `LoopEvent::Shutdown`).
    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            break;
        }

        let event = if let Some(ev) = deferred.pop_front() {
            ev
        } else {
            match event_rx.recv() {
                Ok(ev) => ev,
                Err(_) => break,
            }
        };

        match event {
            LoopEvent::Shutdown => break,
            LoopEvent::Key(first_cmd) => {
                // Fold up to MAX_QUEUED immediately-queued arrow presses into one transition.
                let mut directions = Vec::with_capacity(MAX_QUEUED);
                directions.push(first_cmd.direction);
                while directions.len() < MAX_QUEUED {
                    match event_rx.try_recv() {
                        Ok(LoopEvent::Key(cmd)) => directions.push(cmd.direction),
                        Ok(other) => {
                            deferred.push_back(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                handle_keyboard_snap(
                    &directions,
                    &states,
                    &mut next_gen,
                    &animator,
                    mouse_controller.as_ref(),
                    tracer,
                );
                prune_invalid_states(&states);
                tracer.flush();
            }
            LoopEvent::Mouse(mouse_event) => {
                handle_mouse_event(
                    mouse_event,
                    &states,
                    &animator,
                    mouse_controller.as_ref(),
                    tracer,
                );
                tracer.flush();
            }
        }
    }

    // 6. Deterministic shutdown order: cancel animations (bounded so a hung app
    //    cannot block cleanup) -> stop hooks/controllers -> restore corners & settings.
    tracer.trace_with("shutdown", || json!({}));
    animator.cancel_all_with_timeout(Duration::from_millis(500));
    keyboard_hook.stop();
    if let Some(mut ctrl) = mouse_controller.take() {
        ctrl.stop();
    }
    if let Some(mut passthrough) = elevated_passthrough.take() {
        passthrough.stop();
    }
    drop(event_tx);
    restore_all_window_corners();
    let restore_res = if IS_SESSION_ENDING.load(Ordering::SeqCst) {
        settings_guard.restore_quiet()
    } else {
        settings_guard.restore()
    };
    if let Err(err) = restore_res {
        log_fallback_error(&format!("failed to restore snap settings cleanly: {err}"));
        eprintln!("wws: warning: failed to restore snap settings cleanly: {err}");
    }
    tracer.flush();
    clear_ctrl_handler();
    // Release the single-instance mutex BEFORE destroying the control window so
    // `wws stop && wws restore-settings` / `wws stop && wws run` never race.
    drop(instance_guard);
    ctrl_window.stop();
    Ok(())
}

fn handle_keyboard_snap(
    directions: &[Direction],
    states: &Arc<Mutex<HashMap<isize, WindowState>>>,
    next_gen: &mut u64,
    animator: &Arc<Animator>,
    mouse_ctrl: Option<&MouseController>,
    tracer: &Arc<Tracer>,
) {
    let Some(hwnd) = foreground_window() else {
        return;
    };
    let hwnd_raw = hwnd_to_raw(hwnd);
    let app_name = window_class_name(hwnd);

    if is_foreground_elevated_inaccessible(hwnd) {
        tracer.trace_with("rejected-uipi", || {
            json!({
                "hwnd": hwnd_raw,
                "app": app_name,
                "directions": directions,
                "hint": "elevated foreground window requires elevated wws (install --elevated)",
            })
        });
        return;
    }

    let maximized = is_maximized(hwnd);
    if !is_snappable(hwnd) || (!maximized && !is_resizable(hwnd)) {
        tracer.trace_with("rejected-capability", || {
            json!({
                "hwnd": hwnd_raw,
                "app": app_name,
                "directions": directions,
                "maximized": maximized,
            })
        });
        lock_or_recover(states).remove(&hwnd_raw);
        return;
    }

    let monitors = enumerate_monitors();
    if monitors.is_empty() {
        return;
    }

    // Interrupt any running animation (bounded so a hung app cannot stall the daemon)
    // and get its exact current on-screen outline.
    let interrupted_outline = animator.cancel_for(hwnd);
    let was_animating = interrupted_outline.is_some();

    let Some(current_visible) = visible_rect(hwnd) else {
        return;
    };
    let Some(current_mon_idx) = monitor_index_for_window(hwnd, &monitors) else {
        return;
    };
    let current_mon = monitors[current_mon_idx];

    let prior_state = lock_or_recover(states).get(&hwnd_raw).copied();

    let (tracked, start_mon_idx, base_layout) = if let Some(state) = prior_state {
        if was_animating {
            if let Some(idx) = monitors.iter().position(|m| m.id == state.monitor_id) {
                (true, idx, state.layout)
            } else {
                (false, current_mon_idx, FULL)
            }
        } else {
            let same_mon = state.monitor_id == current_mon.id;
            let frame_matches = same_frame(current_visible, state.frame, DEFAULT_TOLERANCE);
            let max_matches = if state.layout.is_full() {
                maximized
            } else {
                !maximized
            };
            if same_mon && frame_matches && max_matches {
                (true, current_mon_idx, state.layout)
            } else {
                (false, current_mon_idx, FULL)
            }
        }
    } else {
        (false, current_mon_idx, FULL)
    };

    // Fold every queued direction through the pure engine + geometric monitor adjacency.
    let mut layout = base_layout;
    let mut target_mon_idx = start_mon_idx;
    let mut crossings: Vec<Direction> = Vec::new();
    for &dir in directions {
        let neighbor = find_neighbor(&monitors, target_mon_idx, dir);
        let res = step(layout, dir, neighbor.is_some());
        layout = res.layout;
        if let Some(cross_dir) = res.cross {
            if let Some(next_idx) = neighbor {
                target_mon_idx = next_idx;
                crossings.push(cross_dir);
            }
        }
    }

    let target_mon: MonitorRect = monitors[target_mon_idx];
    let target_rect = rectangle(layout, target_mon.work_area);
    let maximize = layout.is_full();

    tracer.trace_with("decision", || {
        json!({
            "hwnd": hwnd_raw,
            "app": app_name,
            "directions": directions,
            "tracked": tracked,
            "interrupted": was_animating,
            "crossings": crossings,
            "targetMonitor": target_mon_idx,
            "layout": layout,
            "target": target_rect,
            "maximize": maximize,
        })
    });

    if tracked
        && !was_animating
        && target_mon_idx == start_mon_idx
        && prior_state.is_some_and(|s| same_frame(target_rect, s.rect, 0) && s.layout == layout)
    {
        tracer.trace_with("unchanged", || {
            json!({
                "hwnd": hwnd_raw,
                "app": app_name,
                "directions": directions,
            })
        });
        return;
    }

    let preserved_floating = if tracked {
        prior_state
            .and_then(|s| s.untiled_rect)
            .or_else(|| mouse_ctrl.and_then(|c| c.untiled_rect(hwnd)))
    } else if let Some(existing) = mouse_ctrl.and_then(|c| c.untiled_rect(hwnd)) {
        Some(existing)
    } else if !maximized {
        Some(current_visible)
    } else {
        normal_rect(hwnd)
    };
    let had_prior_untiled = mouse_ctrl.and_then(|c| c.untiled_rect(hwnd)).is_some();
    if let (Some(ctrl), Some(floating)) = (mouse_ctrl, preserved_floating) {
        ctrl.record_tiled(hwnd, floating);
    }

    let from_rect = interrupted_outline.unwrap_or(current_visible);
    let generation = *next_gen;
    *next_gen = next_gen.wrapping_add(1);

    let prev_state = lock_or_recover(states).insert(
        hwnd_raw,
        WindowState {
            layout,
            monitor_id: target_mon.id,
            rect: target_rect,
            frame: target_rect,
            untiled_rect: preserved_floating,
            generation,
        },
    );

    let states_for_apply = Arc::clone(states);
    let tracer_for_apply = Arc::clone(tracer);
    let work_area = target_mon.work_area;
    let app_for_apply = app_name.clone();
    let monitors_for_apply = monitors;
    let restore_normal_rect = if maximize { preserved_floating } else { None };

    let started = animator.animate_snap(hwnd, from_rect, target_rect, app_name, move |rect| {
        let hw = hwnd_from_raw(hwnd_raw);
        match place_window_with_restore(
            hw,
            rect,
            work_area,
            &monitors_for_apply,
            maximize,
            restore_normal_rect,
        ) {
            Ok(placed) => {
                {
                    let mut map = lock_or_recover(&states_for_apply);
                    if let Some(entry) = map.get_mut(&hwnd_raw) {
                        if entry.generation == generation {
                            entry.frame = placed.visible_rect;
                        }
                    }
                }
                tracer_for_apply.trace_with("placed", || {
                    json!({
                        "hwnd": hwnd_raw,
                        "app": app_for_apply,
                        "frame": placed.visible_rect,
                        "maximized": placed.maximized,
                        "minSizeClamped": placed.min_size_clamped,
                    })
                });
            }
            Err(err) => {
                {
                    let mut map = lock_or_recover(&states_for_apply);
                    if map
                        .get(&hwnd_raw)
                        .is_some_and(|e| e.generation == generation)
                    {
                        map.remove(&hwnd_raw);
                    }
                }
                tracer_for_apply.trace_with("place-error", || {
                    json!({
                        "hwnd": hwnd_raw,
                        "app": app_for_apply,
                        "error": err,
                    })
                });
            }
        }
    });

    if !started {
        // Animation was skipped because a supervised timed-out worker still owns
        // this HWND; roll back optimistic state updates so metadata stays accurate.
        let mut map = lock_or_recover(states);
        if map
            .get(&hwnd_raw)
            .is_some_and(|e| e.generation == generation)
        {
            if let Some(prev) = prev_state {
                map.insert(hwnd_raw, prev);
            } else {
                map.remove(&hwnd_raw);
            }
        }
        if !had_prior_untiled {
            if let Some(ctrl) = mouse_ctrl {
                ctrl.clear_tiled(hwnd);
            }
        }
    }
}

fn handle_mouse_event(
    event: MouseEvent,
    states: &Arc<Mutex<HashMap<isize, WindowState>>>,
    animator: &Arc<Animator>,
    mouse_ctrl: Option<&MouseController>,
    tracer: &Arc<Tracer>,
) {
    match event {
        MouseEvent::DragStarted { hwnd } => {
            let hw = hwnd_from_raw(hwnd);
            let _ = animator.cancel_for(hw);
            restore_window_corners(hw);
            lock_or_recover(states).remove(&hwnd);
            tracer.trace_with("mouse-drag-start", || json!({ "hwnd": hwnd }));
        }
        MouseEvent::Resized { hwnd } => {
            let hw = hwnd_from_raw(hwnd);
            let _ = animator.cancel_for(hw);
            restore_window_corners(hw);
            lock_or_recover(states).remove(&hwnd);
            tracer.trace_with("mouse-resize", || json!({ "hwnd": hwnd }));
        }
        MouseEvent::Untiled {
            hwnd,
            restored_rect,
        } => {
            let hw = hwnd_from_raw(hwnd);
            restore_window_corners(hw);
            lock_or_recover(states).remove(&hwnd);
            tracer.trace_with(
                "mouse-untile",
                || json!({ "hwnd": hwnd, "restoredRect": restored_rect }),
            );
        }
        MouseEvent::WindowDestroyed { hwnd } => {
            let hw = hwnd_from_raw(hwnd);
            let _ = animator.cancel_for(hw);
            restore_window_corners(hw);
            lock_or_recover(states).remove(&hwnd);
        }
        MouseEvent::Snap(req) => {
            handle_mouse_snap(req, states, animator, mouse_ctrl, tracer);
        }
    }
}

fn handle_mouse_snap(
    req: MouseSnapRequest,
    states: &Arc<Mutex<HashMap<isize, WindowState>>>,
    animator: &Arc<Animator>,
    mouse_ctrl: Option<&MouseController>,
    tracer: &Arc<Tracer>,
) {
    let hw = req.as_hwnd();
    if !is_snappable(hw) || (!is_maximized(hw) && !is_resizable(hw)) {
        return;
    }
    let app_name = window_class_name(hw);

    // Per RULES.md: an already mouse-snapped window starts a fresh keyboard sequence.
    lock_or_recover(states).remove(&req.hwnd);

    let had_prior_untiled = mouse_ctrl.and_then(|c| c.untiled_rect(hw)).is_some();
    if let Some(ctrl) = mouse_ctrl {
        ctrl.record_tiled(hw, req.untiled_rect);
    }

    let from_rect = animator.cancel_for(hw).unwrap_or(req.from_rect);
    tracer.trace_with("mouse-snap", || {
        json!({
            "hwnd": req.hwnd,
            "app": app_name,
            "zone": req.zone,
            "monitor": req.monitor_idx,
            "from": from_rect,
            "target": req.target_rect,
            "maximize": req.maximize,
        })
    });

    let tracer_for_apply = Arc::clone(tracer);
    let app_for_apply = app_name.clone();
    let work_area = req.monitor.work_area;
    let maximize = req.maximize;
    let restore_normal_rect = if maximize {
        Some(req.untiled_rect)
    } else {
        None
    };
    let hwnd_raw = req.hwnd;
    let monitors = enumerate_monitors();

    let started = animator.animate_snap(hw, from_rect, req.target_rect, app_name, move |rect| {
        let target_hw = hwnd_from_raw(hwnd_raw);
        match place_window_with_restore(
            target_hw,
            rect,
            work_area,
            &monitors,
            maximize,
            restore_normal_rect,
        ) {
            Ok(placed) => {
                tracer_for_apply.trace_with("mouse-placed", || {
                    json!({
                        "hwnd": hwnd_raw,
                        "app": app_for_apply,
                        "frame": placed.visible_rect,
                        "maximized": placed.maximized,
                        "minSizeClamped": placed.min_size_clamped,
                    })
                });
            }
            Err(err) => {
                tracer_for_apply.trace_with("mouse-place-error", || {
                    json!({
                        "hwnd": hwnd_raw,
                        "app": app_for_apply,
                        "error": err,
                    })
                });
            }
        }
    });

    if !started && !had_prior_untiled {
        if let Some(ctrl) = mouse_ctrl {
            ctrl.clear_tiled(hw);
        }
    }
}

fn prune_invalid_states(states: &Arc<Mutex<HashMap<isize, WindowState>>>) {
    let mut map = lock_or_recover(states);
    if map.len() > 64 {
        map.retain(|&raw, _| is_valid_window(hwnd_from_raw(raw)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn cli_parses_all_subcommands_and_flags() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        match parse_args(&s(&[])) {
            Ok(Command::Run(opts)) => {
                assert!(opts.full_disable_snap);
                assert!(!opts.no_animate);
                assert!(!opts.no_mouse_snap);
            }
            other => panic!("unexpected default parse result: {other:?}"),
        }
        match parse_args(&s(&["run", "--keep-win-arranging"])) {
            Ok(Command::Run(opts)) => {
                assert!(!opts.full_disable_snap);
            }
            other => panic!("unexpected --keep-win-arranging result: {other:?}"),
        }
        assert!(matches!(parse_args(&s(&["status"])), Ok(Command::Status)));
        assert!(matches!(parse_args(&s(&["stop"])), Ok(Command::Stop)));
        assert!(matches!(
            parse_args(&s(&["uninstall"])),
            Ok(Command::Uninstall)
        ));
        assert!(matches!(
            parse_args(&s(&["restore-settings"])),
            Ok(Command::RestoreSettings)
        ));
        assert!(matches!(
            parse_args(&s(&["install"])),
            Ok(Command::Install { elevated: false })
        ));
        assert!(matches!(
            parse_args(&s(&["install", "--elevated"])),
            Ok(Command::Install { elevated: true })
        ));

        match parse_args(&s(&[
            "run",
            "--debug-log",
            "C:\\temp\\wws.jsonl",
            "--no-animate",
            "--safe-animation",
            "--full-disable-snap",
            "--no-mouse-snap",
        ])) {
            Ok(Command::Run(opts)) => {
                assert_eq!(opts.debug_log, Some(PathBuf::from("C:\\temp\\wws.jsonl")));
                assert!(opts.no_animate);
                assert!(opts.safe_animation);
                assert!(opts.full_disable_snap);
                assert!(opts.no_mouse_snap);
            }
            other => panic!("unexpected parse result: {other:?}"),
        }

        assert!(parse_args(&s(&["run", "--debug-log"])).is_err());
        assert!(parse_args(&s(&["unknown"])).is_err());
    }

    #[test]
    fn resolve_logon_task_exe_prefers_sibling_wwsw() {
        let dir = env::temp_dir().join(format!("wws-resolve-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let wws = dir.join("wws.exe");
        fs::write(&wws, b"dummy").unwrap();
        assert_eq!(resolve_logon_task_exe(&wws), wws);

        let wwsw = dir.join("wwsw.exe");
        fs::write(&wwsw, b"dummy").unwrap();
        assert_eq!(resolve_logon_task_exe(&wws), wwsw);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_window_starts_receives_wm_close_and_drops_cleanly() {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        let mut ctrl = ControlWindowGuard::start().expect("control window should start");
        let hwnd = HWND(ctrl.hwnd_raw as *mut c_void);
        let found = find_control_windows();
        assert!(
            found.iter().any(|h| h.0 as isize == ctrl.hwnd_raw),
            "control window should be discoverable by class name"
        );

        // Posting WM_CLOSE requests shutdown while keeping the control window
        // alive until ControlWindowGuard::stop() completes teardown.
        // SAFETY: `hwnd` is the live control window created by `ControlWindowGuard::start`.
        let _ = unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) };
        let deadline = Instant::now() + Duration::from_secs(1);
        while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(SHUTDOWN_REQUESTED.load(Ordering::SeqCst));
        assert!(
            // SAFETY: `IsWindow` safely validates any HWND value.
            unsafe { IsWindow(hwnd).as_bool() },
            "control window must remain alive during teardown until stop()"
        );

        ctrl.stop();
        assert!(
            !find_control_windows()
                .iter()
                .any(|h| h.0 as isize == hwnd.0 as isize),
            "control window should be destroyed after stop"
        );
    }

    #[test]
    fn single_instance_guard_blocks_duplicate_until_dropped() {
        let name = format!(
            "Local\\WindowsWindowSnapping_TestMutex_{}",
            std::process::id()
        );
        let guard = match SingleInstanceGuard::try_acquire_named(&name).unwrap() {
            SingleInstanceAcquire::Acquired(g) => g,
            SingleInstanceAcquire::AlreadyRunning { .. } => {
                panic!("first acquisition of unique test mutex should succeed")
            }
        };
        assert!(matches!(
            SingleInstanceGuard::try_acquire_named(&name).unwrap(),
            SingleInstanceAcquire::AlreadyRunning { .. }
        ));
        drop(guard);
        assert!(matches!(
            SingleInstanceGuard::try_acquire_named(&name).unwrap(),
            SingleInstanceAcquire::Acquired(_)
        ));
    }
}
