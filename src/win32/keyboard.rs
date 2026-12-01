//! Low-level Win32 keyboard hook (`WH_KEYBOARD_LL`) intercepting `Win+Arrow`.
//!
//! Runs on a dedicated thread with its own Win32 message loop so the hook
//! callback always finishes in well under 1 ms and never gets unhooked by
//! Windows (`LowLevelHooksTimeout`).
//!
//! Behaviour:
//! - Intercepts `Win+Left`, `Win+Right`, `Win+Up`, `Win+Down`.
//! - Leaves `Win+Shift+Arrow`, `Win+Ctrl+Arrow`, `Win+Alt+Arrow` untouched.
//! - Ignores keyboard autorepeat by tracking pressed/swallowed arrow state.
//! - Swallows matched arrow keydown & keyup and injects a neutral `VK_NONAME`
//!   (`0xFC`) mask key via `SendInput` so releasing `Win` never opens the
//!   Windows Start Menu.

use std::cell::RefCell;
use std::mem::size_of;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_LEFT, VK_LWIN, VK_MENU, VK_NONAME, VK_RIGHT, VK_RWIN,
    VK_SHIFT, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK,
    KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::core::engine::Direction;
use crate::win32::catch_ffi_unwind;
use crate::win32::elevation::is_elevated;
use crate::win32::passthrough::cached_foreground_elevated;
use crate::win32::window::is_foreground_elevated_inaccessible;

/// Tag placed in `KEYBDINPUT::dwExtraInfo` so our hook immediately recognizes
/// its own injected `VK_NONAME` mask key.
const WWS_MASK_EXTRA_INFO: usize = 0x5757_534D; // "WWSM"

/// Command emitted on the channel when the user presses `Win+Arrow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapCommand {
    pub direction: Direction,
}

#[derive(Debug, Default)]
struct ArrowTracker {
    /// Physical pressed state for `[Left, Right, Up, Down]`.
    down: [bool; 4],
    /// Whether the current press of `[Left, Right, Up, Down]` was swallowed by us.
    swallowed: [bool; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    PassThrough,
    SwallowOnly,
    SwallowAndEmit(Direction),
}

impl ArrowTracker {
    fn index(dir: Direction) -> usize {
        match dir {
            Direction::Left => 0,
            Direction::Right => 1,
            Direction::Up => 2,
            Direction::Down => 3,
        }
    }

    /// Pure state transition for an arrow key event, easy to unit-test.
    fn handle_arrow(
        &mut self,
        dir: Direction,
        is_key_down: bool,
        win_down: bool,
        other_modifiers_down: bool,
    ) -> KeyAction {
        let idx = Self::index(dir);
        if is_key_down {
            let was_down = self.down[idx];
            self.down[idx] = true;

            if self.swallowed[idx] {
                if win_down {
                    // Autorepeat of an already-swallowed Win+Arrow hold.
                    return KeyAction::SwallowOnly;
                }
                // Win is no longer held, so a previous keyup was likely lost
                // across a UAC/secure-desktop transition. Reset and pass through.
                self.swallowed[idx] = false;
                return KeyAction::PassThrough;
            }

            if !was_down && win_down && !other_modifiers_down {
                self.swallowed[idx] = true;
                return KeyAction::SwallowAndEmit(dir);
            }

            KeyAction::PassThrough
        } else {
            self.down[idx] = false;
            if self.swallowed[idx] {
                self.swallowed[idx] = false;
                KeyAction::SwallowOnly
            } else {
                KeyAction::PassThrough
            }
        }
    }
}

struct HookThreadState {
    emit: Box<dyn Fn(SnapCommand) + Send>,
    tracker: ArrowTracker,
    /// Fallback 1-entry cache `(hwnd_raw, elevated)` used only when the
    /// lock-free foreground watcher cache misses (e.g. passthrough inactive),
    /// ensuring autorepeat never repeats cross-process token queries.
    last_fg_check: Option<(isize, bool)>,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookThreadState>> = const { RefCell::new(None) };
}

#[inline]
fn is_vk_down(vk: VIRTUAL_KEY) -> bool {
    // SAFETY: `GetAsyncKeyState` is a pure read-only Win32 key-state query.
    unsafe { (GetAsyncKeyState(i32::from(vk.0)) as u16 & 0x8000) != 0 }
}

#[inline]
fn direction_from_vk(vk: u32) -> Option<Direction> {
    if vk == u32::from(VK_LEFT.0) {
        Some(Direction::Left)
    } else if vk == u32::from(VK_RIGHT.0) {
        Some(Direction::Right)
    } else if vk == u32::from(VK_UP.0) {
        Some(Direction::Up)
    } else if vk == u32::from(VK_DOWN.0) {
        Some(Direction::Down)
    } else {
        None
    }
}

/// Injects a neutral `VK_NONAME` (`0xFC`) keydown + keyup while `Win` is held
/// so releasing `Win` does not trigger the Start Menu.
fn inject_start_menu_mask() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_NONAME,
                    wScan: 0,
                    dwFlags: Default::default(),
                    time: 0,
                    dwExtraInfo: WWS_MASK_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_NONAME,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: WWS_MASK_EXTRA_INFO,
                },
            },
        },
    ];
    // SAFETY: `inputs` is a valid stack array of 2 `INPUT` structs with exact `cbSize`.
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Fallback `CallNextHookEx` is always safe to invoke on `WH_KEYBOARD_LL`.
    let pass_through = || unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };

    catch_ffi_unwind(LRESULT(0), || {
        if code < 0 || lparam.0 == 0 {
            return pass_through();
        }

        // SAFETY: For `WH_KEYBOARD_LL` with `code >= 0` (`HC_ACTION`), Windows
        // guarantees `lparam` points to a valid `KBDLLHOOKSTRUCT` for the call duration.
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

        // Immediately pass through our own injected Start-Menu mask key.
        if kb.dwExtraInfo == WWS_MASK_EXTRA_INFO || kb.vkCode == u32::from(VK_NONAME.0) {
            return pass_through();
        }

        let Some(direction) = direction_from_vk(kb.vkCode) else {
            return pass_through();
        };

        let msg = wparam.0 as u32;
        let is_key_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_key_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if !is_key_down && !is_key_up {
            return pass_through();
        }

        let win_down = is_vk_down(VK_LWIN) || is_vk_down(VK_RWIN);
        // Only query Shift/Ctrl/Alt when Win is actually held on keydown,
        // avoiding 9+ extra syscalls on ordinary arrow key presses.
        let other_mods = is_key_down
            && win_down
            && (is_vk_down(VK_SHIFT) || is_vk_down(VK_CONTROL) || is_vk_down(VK_MENU));

        let action = HOOK_STATE.with(|cell| {
            let Ok(mut guard) = cell.try_borrow_mut() else {
                return KeyAction::PassThrough;
            };
            let Some(state) = guard.as_mut() else {
                return KeyAction::PassThrough;
            };

            // On a non-elevated install, never swallow Win+Arrow when an elevated
            // window is focused so Windows' built-in snapping can still handle it.
            // Prefer the lock-free cache updated by `ElevatedSnapPassthrough` to
            // keep `OpenProcess`/`OpenProcessToken` off the hook critical path.
            if is_key_down && win_down && !other_mods && !is_elevated() {
                // SAFETY: `GetForegroundWindow` is a fast read-only Win32 query.
                let fg = unsafe { GetForegroundWindow() };
                if !fg.0.is_null() {
                    let fg_raw = fg.0 as isize;
                    let fg_elevated = if let Some(cached) = cached_foreground_elevated(fg) {
                        state.last_fg_check = Some((fg_raw, cached));
                        cached
                    } else if let Some((prev_raw, prev_elevated)) = state.last_fg_check {
                        if prev_raw == fg_raw {
                            prev_elevated
                        } else {
                            let val = is_foreground_elevated_inaccessible(fg);
                            state.last_fg_check = Some((fg_raw, val));
                            val
                        }
                    } else {
                        let val = is_foreground_elevated_inaccessible(fg);
                        state.last_fg_check = Some((fg_raw, val));
                        val
                    };
                    if fg_elevated {
                        return KeyAction::PassThrough;
                    }
                }
            }

            let act = state
                .tracker
                .handle_arrow(direction, is_key_down, win_down, other_mods);
            if let KeyAction::SwallowAndEmit(dir) = act {
                (state.emit)(SnapCommand { direction: dir });
            }
            act
        });

        match action {
            KeyAction::PassThrough => pass_through(),
            KeyAction::SwallowOnly => LRESULT(1),
            KeyAction::SwallowAndEmit(_) => {
                inject_start_menu_mask();
                LRESULT(1)
            }
        }
    })
}

/// RAII handle for the dedicated `WH_KEYBOARD_LL` hook thread.
///
/// Dropping the handle posts `WM_QUIT` to the hook thread, unhooks cleanly,
/// and joins the thread.
pub struct KeyboardHook {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl KeyboardHook {
    /// Installs the `WH_KEYBOARD_LL` hook on a dedicated Win32 message-loop
    /// thread and sends matched `Win+Arrow` commands to `tx`.
    pub fn start(tx: mpsc::Sender<SnapCommand>) -> Result<Self, String> {
        Self::start_with(move |cmd| {
            let _ = tx.send(cmd);
        })
    }

    /// Installs the `WH_KEYBOARD_LL` hook on a dedicated Win32 message-loop
    /// thread and invokes `emit` (must be non-blocking, e.g. `mpsc::Sender::send`)
    /// for each matched `Win+Arrow` command.
    pub fn start_with(emit: impl Fn(SnapCommand) + Send + 'static) -> Result<Self, String> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let join_handle = thread::Builder::new()
            .name("wws-keyboard-hook".to_string())
            .spawn(move || {
                // Force creation of this thread's Win32 message queue before
                // signalling ready so PostThreadMessageW(WM_QUIT) can never race.
                let mut msg = MSG::default();
                // SAFETY: `PeekMessageW(..., PM_NOREMOVE)` creates the message queue.
                unsafe {
                    let _ = PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_NOREMOVE);
                }

                HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HookThreadState {
                        emit: Box::new(emit),
                        tracker: ArrowTracker::default(),
                        last_fg_check: None,
                    });
                });

                // SAFETY: `GetModuleHandleW(None)` retrieves the current executable's HMODULE.
                let hmod = unsafe { GetModuleHandleW(PCWSTR::null()).ok() };
                // SAFETY: Installs a global `WH_KEYBOARD_LL` hook whose callback runs
                // on this thread's message loop and is unhooked before thread exit.
                let hook = match unsafe {
                    SetWindowsHookExW(
                        WH_KEYBOARD_LL,
                        Some(low_level_keyboard_proc),
                        hmod.unwrap_or_default(),
                        0,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        HOOK_STATE.with(|cell| {
                            *cell.borrow_mut() = None;
                        });
                        let _ = ready_tx.send(Err(format!("SetWindowsHookExW failed: {e}")));
                        return;
                    }
                };

                // SAFETY: `GetCurrentThreadId` has no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                if ready_tx.send(Ok(tid)).is_err() {
                    HOOK_STATE.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    // SAFETY: `hook` is the valid handle returned by `SetWindowsHookExW`.
                    unsafe {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                    return;
                }

                // Standard Win32 message pump until WM_QUIT or error (-1).
                loop {
                    // SAFETY: Standard Win32 thread message loop with valid stack `MSG`.
                    let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                    if ret.0 <= 0 {
                        break;
                    }
                    // SAFETY: `msg` was populated by `GetMessageW` on this thread.
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                }

                HOOK_STATE.with(|cell| {
                    *cell.borrow_mut() = None;
                });
                // SAFETY: `hook` is owned by this thread and unhooked exactly once.
                unsafe {
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .map_err(|e| format!("failed to spawn keyboard hook thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                join_handle: Some(join_handle),
            }),
            Ok(Err(e)) => {
                let _ = join_handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err("keyboard hook thread exited before initialization completed".to_string())
            }
        }
    }

    /// Stops the keyboard hook thread and waits for it to exit cleanly.
    pub fn stop(&mut self) {
        if let Some(handle) = self.join_handle.take() {
            // SAFETY: `self.thread_id` was captured after the hook thread created
            // its message queue; posting `WM_QUIT` wakes `GetMessageW` cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            let _ = handle.join();
        }
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_autorepeat_and_swallows_matching_keyup() {
        let mut t = ArrowTracker::default();
        // Initial Win+Left down -> emit and swallow
        assert_eq!(
            t.handle_arrow(Direction::Left, true, true, false),
            KeyAction::SwallowAndEmit(Direction::Left)
        );
        // Autorepeat down -> swallow only, no duplicate emit
        assert_eq!(
            t.handle_arrow(Direction::Left, true, true, false),
            KeyAction::SwallowOnly
        );
        // Keyup even after Win was released -> still swallow matched keyup
        assert_eq!(
            t.handle_arrow(Direction::Left, false, false, false),
            KeyAction::SwallowOnly
        );
        // Subsequent normal Left press -> pass through
        assert_eq!(
            t.handle_arrow(Direction::Left, true, false, false),
            KeyAction::PassThrough
        );
    }

    #[test]
    fn leaves_win_shift_ctrl_alt_combos_untouched() {
        let mut t = ArrowTracker::default();
        // Win+Shift+Right -> pass through both down and up
        assert_eq!(
            t.handle_arrow(Direction::Right, true, true, true),
            KeyAction::PassThrough
        );
        assert_eq!(
            t.handle_arrow(Direction::Right, false, true, true),
            KeyAction::PassThrough
        );
    }

    #[test]
    fn arrow_held_before_win_does_not_snap() {
        let mut t = ArrowTracker::default();
        // Arrow pressed without Win
        assert_eq!(
            t.handle_arrow(Direction::Up, true, false, false),
            KeyAction::PassThrough
        );
        // Autorepeat after Win is pressed -> still pass through
        assert_eq!(
            t.handle_arrow(Direction::Up, true, true, false),
            KeyAction::PassThrough
        );
        assert_eq!(
            t.handle_arrow(Direction::Up, false, true, false),
            KeyAction::PassThrough
        );
    }

    #[test]
    fn recovers_if_keyup_lost_across_uac() {
        let mut t = ArrowTracker::default();
        assert_eq!(
            t.handle_arrow(Direction::Down, true, true, false),
            KeyAction::SwallowAndEmit(Direction::Down)
        );
        // Suppose keyup was lost on secure desktop; user later presses Down without Win
        assert_eq!(
            t.handle_arrow(Direction::Down, true, false, false),
            KeyAction::PassThrough
        );
    }
}
