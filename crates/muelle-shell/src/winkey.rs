//! Taking a tap of the Windows key from Start: Launchpad opens instead, or
//! Start on the display with the pointer.
//!
//! Windows does not let a program claim the key as a shortcut, so a low level
//! keyboard hook watches for it being pressed and released with nothing else.

use std::cell::RefCell;
use std::sync::mpsc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LWIN, VK_MENU,
    VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE,
    PeekMessageW, PostMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

/// A key no keyboard has. Windows opens Start only for a Windows key released
/// with nothing pressed in between, so this is pressed in between.
const MASK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// Whether the Windows key held down is still on its own.
#[derive(Default)]
struct Tap {
    held: Option<u16>,
    alone: bool,
}

impl Tap {
    /// A key went down. `repeat` is a key already down, `others` a modifier
    /// held along with it.
    fn press(&mut self, key: u16, repeat: bool, others: bool) {
        if !is_windows(key) {
            self.alone = false;
        } else if !repeat {
            // A release can go unseen, as after locking the PC, so a new
            // press starts over.
            self.alone = !others && self.held.is_none_or(|held| held == key);
            self.held = Some(key);
        }
    }

    /// Any non-Windows key went down while a Windows key may be held.
    fn press_other(&mut self) {
        self.alone = false;
    }

    /// A key came up. `true` if it ends a tap of the Windows key.
    fn release(&mut self, key: u16) -> bool {
        if self.held != Some(key) {
            return false;
        }
        self.held = None;
        std::mem::take(&mut self.alone)
    }
}

fn is_windows(key: u16) -> bool {
    key == VK_LWIN.0 || key == VK_RWIN.0
}

thread_local! {
    /// The window to tell, the message to post it, and the key so far. The
    /// hook runs on the thread that set it.
    static STATE: RefCell<(isize, u32, Tap)> = RefCell::default();
}

fn down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: Reads the state of one key.
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

fn stroke(key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

/// Releases the Windows key in place of the release being held back, with the
/// mask before it. Sending input also lets this process take the foreground.
fn release_masked(key: u16) -> bool {
    let inputs = [
        stroke(MASK, KEYBD_EVENT_FLAGS(0)),
        stroke(MASK, KEYEVENTF_KEYUP),
        stroke(VIRTUAL_KEY(key), KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY),
    ];
    // SAFETY: A slice of complete inputs and the size of one.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    sent == inputs.len() as u32
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: For this hook, lparam points at the key's details.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let key = event.vkCode as u16;
        // Windows keys sent by programs keep opening Start, the dock's own
        // Start button among them.
        let sent = event.flags.contains(LLKHF_INJECTED);
        if !(sent && (is_windows(key) || key == MASK.0)) {
            let message = wparam.0 as u32;
            let pressed = message == WM_KEYDOWN || message == WM_SYSKEYDOWN;
            let tell = STATE.with_borrow_mut(|(window, message, tap)| {
                if pressed {
                    if is_windows(key) {
                        let others = [VK_CONTROL, VK_SHIFT, VK_MENU].into_iter().any(down);
                        tap.press(key, down(VIRTUAL_KEY(key)), others);
                    } else {
                        // Fast path for game input (WASD, modifiers, actions):
                        // zero Win32 syscalls inside WH_KEYBOARD_LL.
                        tap.press_other();
                    }
                    None
                } else {
                    tap.release(key).then_some((*window, *message))
                }
            });
            if let Some((window, message)) = tell
                && release_masked(key)
            {
                // SAFETY: Posting to the watching window, which may be gone.
                unsafe {
                    let _ =
                        PostMessageW(Some(HWND(window as *mut _)), message, WPARAM(0), LPARAM(0));
                }
                return LRESULT(1);
            }
        }
    }
    // SAFETY: Passing the event on as it came.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// The hook, on a thread of its own so that nothing the window does can delay
/// typing. Dropping it gives the key back to Windows.
pub struct WinKey {
    thread: u32,
    join: Option<JoinHandle<()>>,
}

impl WinKey {
    /// Posts `tap_message` to `window` for each tap, in place of Start opening.
    pub fn watch(window: HWND, tap_message: u32) -> Option<Self> {
        let window = window.0 as isize;
        let (ready, started) = mpsc::channel();
        let join = std::thread::Builder::new()
            .name("muelle-winkey".into())
            .spawn(move || {
                // Keep the hook responsive under 100% game CPU load so Windows
                // never hits LowLevelHooksTimeout and bypasses or drops it.
                crate::power::set_thread_efficiency(false);
                let mut message = MSG::default();
                STATE.with_borrow_mut(|state| {
                    state.0 = window;
                    state.1 = tap_message;
                });
                // SAFETY: The queue is made before the thread's id is given out,
                // priority affects only this dedicated hook thread, and the hook
                // is removed by the thread that set it.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
                    let Ok(set) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) else {
                        return;
                    };
                    let _ = ready.send(GetCurrentThreadId());
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {}
                    let _ = UnhookWindowsHookEx(set);
                }
            })
            .ok()?;
        Some(Self {
            thread: started.recv().ok()?,
            join: Some(join),
        })
    }
}

impl Drop for WinKey {
    fn drop(&mut self) {
        // SAFETY: Ends the message loop of our own thread.
        let asked = unsafe { PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if asked.is_ok()
            && let Some(join) = self.join.take()
        {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIN: u16 = VK_LWIN.0;
    const D: u16 = 0x44;

    #[test]
    fn only_a_tap_of_the_windows_key_alone_counts() {
        let mut tap = Tap::default();
        tap.press(WIN, false, false);
        tap.press(WIN, true, false);
        assert!(tap.release(WIN));
        // A combination, and the release of its other key first.
        tap.press(WIN, false, false);
        tap.press(D, false, false);
        assert!(!tap.release(D));
        assert!(!tap.release(WIN));
        // Control held before it.
        tap.press(WIN, false, true);
        assert!(!tap.release(WIN));
        // Both Windows keys.
        tap.press(WIN, false, false);
        tap.press(VK_RWIN.0, false, false);
        assert!(!tap.release(VK_RWIN.0));
    }

    #[test]
    fn a_release_never_seen_does_not_spoil_the_next_tap() {
        let mut tap = Tap::default();
        tap.press(WIN, false, false);
        tap.press(0x4C, false, false);
        tap.press(WIN, false, false);
        assert!(tap.release(WIN));
    }

    #[test]
    fn fast_path_non_windows_keys_cancel_combination_without_spoiling_subsequent_taps() {
        let mut tap = Tap::default();
        // Rapid game WASD presses before pressing Win must leave Win working.
        for _ in 0..8 {
            tap.press_other();
            assert!(!tap.release(0x57)); // 'W'
        }
        tap.press(WIN, false, false);
        assert!(tap.release(WIN));

        // Pressing another key via the zero-syscall fast path while Win is held
        // cancels the tap so Win+G / Win+Shift+S shortcuts still belong to Windows.
        tap.press(WIN, false, false);
        tap.press_other();
        assert!(!tap.release(0x47)); // 'G'
        assert!(!tap.release(WIN));
    }
}
