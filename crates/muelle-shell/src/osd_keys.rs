//! Intercepting hardware volume keys so Muelle can draw its own macOS-style
//! HUD instead of Windows' built-in volume flyout.
//!
//! Runs a lightweight low-level keyboard hook on a dedicated thread (just like
//! `winkey.rs`) so nothing on the UI thread can delay typing. Dropping
//! `OsdKeys` unhooks cleanly and gives the keys back to Windows.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetThreadPriority,
    THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_CAPITAL, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetMessageW,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HC_ACTION, IsWindowVisible,
    KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, SW_HIDE,
    SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP,
    WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PWSTR};

static NATIVE_OSD_SUPPRESS: AtomicBool = AtomicBool::new(false);
static OEM_OSD_SUPPRESS: AtomicBool = AtomicBool::new(false);
static INTERCEPT_VOLUME_KEYS: AtomicBool = AtomicBool::new(true);
static WATCH_CAPS_LOCK: AtomicBool = AtomicBool::new(true);
static CAPS_HELD: AtomicBool = AtomicBool::new(false);
static OEM_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);
static TRANSIENT_SUPPRESS_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Arms suppression of OEM/peripheral OSD windows (e.g. Logitech Options+,
/// ThinkPad `tposd.exe`, Dell/HP/Asus/Acer overlays) for `duration` so Muelle
/// hides only the indicators it replaces (Volume, Brightness, Caps Lock)
/// without hiding unrelated OEM keys (Mic Mute, Camera, Num Lock).
pub fn arm_oem_osd_suppress(duration: Duration) {
    let now = monotonic_ms();
    let until = now.saturating_add(duration.as_millis() as u64);
    OEM_SUPPRESS_UNTIL_MS.fetch_max(until, Ordering::AcqRel);
    let transient_until = now.saturating_add(TRANSIENT_OVERLAY_WINDOW.as_millis() as u64);
    TRANSIENT_SUPPRESS_UNTIL_MS.fetch_max(transient_until, Ordering::AcqRel);
}

fn oem_osd_suppress_active() -> bool {
    monotonic_ms() <= OEM_SUPPRESS_UNTIL_MS.load(Ordering::Acquire)
}

fn transient_overlay_suppress_active() -> bool {
    monotonic_ms() <= TRANSIENT_SUPPRESS_UNTIL_MS.load(Ordering::Acquire)
}

/// Duration to suppress known OEM/peripheral OSD popups after Muelle handles
/// Caps Lock, Volume, or Brightness.
const OEM_SUPPRESS_WINDOW: Duration = Duration::from_millis(3000);
/// Tighter window right after a handled key press for suppressing unknown
/// third-party newly-shown click-through HUD overlays.
const TRANSIENT_OVERLAY_WINDOW: Duration = Duration::from_millis(700);

/// Enables or disables automatic hiding of Windows' native brightness/volume
/// flyout (`XamlExplorerHostIslandWindow` / `NativeHWNDHost`) when Muelle's
/// macOS-style OSD is active.
pub fn set_suppress_native_osd(enabled: bool) {
    NATIVE_OSD_SUPPRESS.store(enabled, Ordering::Release);
}

/// Enables or disables automatic hiding of OEM/peripheral OSD popups (Caps Lock,
/// Volume, Brightness) when either Muelle's media HUD or Caps Lock HUD is active.
pub fn set_suppress_oem_osd(enabled: bool) {
    OEM_OSD_SUPPRESS.store(enabled, Ordering::Release);
}

/// Enables or disables intercepting hardware volume keys (`VK_VOLUME_*`).
pub fn set_intercept_volume_keys(enabled: bool) {
    INTERCEPT_VOLUME_KEYS.store(enabled, Ordering::Release);
}

/// Enables or disables observing Caps Lock (`VK_CAPITAL`) for Muelle's HUD.
pub fn set_watch_caps_lock(enabled: bool) {
    WATCH_CAPS_LOCK.store(enabled, Ordering::Release);
}

fn process_pid_and_basename_lower(hwnd: HWND) -> Option<(u32, String)> {
    let mut pid = 0u32;
    // SAFETY: Standard read-only PID query on a window handle.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    // SAFETY: Opens process with minimal query-only access and always closes handle.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !ok || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    let base = full.rsplit(['\\', '/']).next()?.to_lowercase();
    Some((pid, base))
}

fn is_oem_osd_exe(exe: &str) -> bool {
    matches!(
        exe,
        // Lenovo / ThinkPad
        "tposd.exe"
            | "tposdsvc.exe"
            | "tpnumlkd.exe"
            | "tpfnf5.exe"
            | "shtctky.exe"
            | "fnhotkeywidget.exe"
            | "utility.exe"
            | "lenovoutilityui.exe"
            | "lenovohotkeys.exe"
            | "fnhotkeyutility.exe"
            // Logitech Options / Options+ / G Hub / SetPoint
            | "logioptionsplus_agent.exe"
            | "logioptionsplus_appbroker.exe"
            | "logioverlay.exe"
            | "logioptions.exe"
            | "setpoint.exe"
            | "lghub_agent.exe"
            | "lghub_system_tray.exe"
            // Dell / Alienware
            | "quickset.exe"
            | "dellperipheralmanager.exe"
            | "ddvdatacollector.exe"
            | "awscns.exe"
            | "dpm.exe"
            // HP
            | "hposd.exe"
            | "hpsyseventutility.exe"
            | "hphotkeymonitor.exe"
            | "hpmsgsvc.exe"
            | "hpqkygrp.exe"
            // Asus
            | "asusosd.exe"
            | "atkexcomsvc.exe"
            | "atkosd2.exe"
            | "armourycrate.usersessionhelper.exe"
            | "asusoptimization.exe"
            // Acer
            | "qa_mgr.exe"
            | "quickaccess.exe"
            | "epowersvr.exe"
            // MSI / Generic Caps Lock OSD utilities
            | "msicenter.exe"
            | "scm.exe"
            | "osd.exe"
            | "capslockosd.exe"
            | "keyindicator.exe"
            | "traystatus.exe"
            | "capslockindicator.exe"
    )
}

fn is_protected_shell_exe(exe: &str) -> bool {
    matches!(
        exe,
        "muelle.exe"
            | "muelle-settings.exe"
            | "explorer.exe"
            | "startmenuexperiencehost.exe"
            | "searchapp.exe"
            | "searchhost.exe"
            | "shellexperiencehost.exe"
            | "textinputhost.exe"
            | "dwm.exe"
    )
}

fn is_osd_window_to_hide(hwnd: HWND, newly_shown: bool) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let suppress_native = NATIVE_OSD_SUPPRESS.load(Ordering::Acquire);
    let suppress_oem = OEM_OSD_SUPPRESS.load(Ordering::Acquire);
    if !suppress_native && !suppress_oem {
        return false;
    }
    // SAFETY: Standard read-only Win32 queries on a top-level HWND.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut buf) as usize;
        if len == 0 {
            return false;
        }
        let class = String::from_utf16_lossy(&buf[..len]);
        let is_win11 = suppress_native && class == "XamlExplorerHostIslandWindow";
        let is_win10 = suppress_native && class == "NativeHWNDHost";

        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;

        if is_win11 || is_win10 {
            // Start Menu, Quick Settings, Search and Notification Center are
            // activatable; hardware volume/brightness pills are non-activating.
            if (ex & WS_EX_NOACTIVATE.0) == 0 {
                return false;
            }
            if (ex & (WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0)) == 0 {
                return false;
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err() {
                return false;
            }
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            // Hardware confirmator pills are compact; scale generously for 100%–250% DPI.
            if !(50..=600).contains(&w) || !(24..=320).contains(&h) {
                return false;
            }
            if is_win11 {
                let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if !GetMonitorInfoW(hmon, &mut info).as_bool() {
                    return false;
                }
                let mon = info.rcMonitor;
                let mon_cx = (mon.left + mon.right) / 2;
                let win_cx = (rect.left + rect.right) / 2;
                let mon_mid_y = (mon.top + mon.bottom) / 2;
                // Win11 brightness/volume pill sits centered near the bottom edge.
                return (win_cx - mon_cx).abs() <= 180 && rect.top >= mon_mid_y;
            }
            return true;
        }

        if !suppress_oem || !oem_osd_suppress_active() {
            return false;
        }

        // OEM / peripheral OSD overlays (e.g. Logitech Options+ Qt overlay,
        // ThinkPad tposd) frequently omit WS_EX_NOACTIVATE and use
        // WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED.
        if (ex & WS_EX_TOPMOST.0) == 0
            || (ex & WS_EX_APPWINDOW.0) != 0
            || (style & WS_CAPTION.0) != 0
        {
            return false;
        }
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0)) == 0 {
            return false;
        }

        let Some((pid, exe)) = process_pid_and_basename_lower(hwnd) else {
            return false;
        };
        if pid == std::process::id() || is_protected_shell_exe(&exe) {
            return false;
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;

        if is_oem_osd_exe(&exe) {
            // Skip 1x1 idle sentinel windows (e.g. ThinkPad tposd.exe) while
            // matching any real compact or scaled OEM OSD overlay.
            return (3..=800).contains(&w) && (3..=600).contains(&h);
        }

        // Fallback for unlisted laptop/keyboard utilities: only when a compact,
        // click-through topmost toolwindow is newly shown right after the key.
        newly_shown
            && transient_overlay_suppress_active()
            && (ex & WS_EX_TOOLWINDOW.0) != 0
            && (ex & WS_EX_TRANSPARENT.0) != 0
            && (30..=600).contains(&w)
            && (24..=420).contains(&h)
    }
}

/// Hides `hwnd` immediately if Muelle's OSD is enabled and `hwnd` matches
/// Windows' native volume/brightness flyout pill or an OEM/peripheral OSD.
/// Pass `newly_shown = true` for `EVENT_OBJECT_SHOW` / `EVENT_OBJECT_CREATE`.
pub fn hide_native_osd_window(hwnd: HWND, newly_shown: bool) {
    if is_osd_window_to_hide(hwnd, newly_shown) {
        // SAFETY: Standard Win32 ShowWindow(SW_HIDE) on the matched OSD flyout.
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Scans top-level windows once and hides Windows' native brightness/volume
/// flyout or armed OEM OSD overlays if currently visible.
pub fn hide_native_osd_scan() {
    if !NATIVE_OSD_SUPPRESS.load(Ordering::Acquire) && !OEM_OSD_SUPPRESS.load(Ordering::Acquire) {
        return;
    }
    unsafe extern "system" fn cb(hwnd: HWND, _: LPARAM) -> BOOL {
        if is_osd_window_to_hide(hwnd, false) {
            // SAFETY: Standard Win32 ShowWindow(SW_HIDE) on the matched OSD flyout.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        BOOL(1)
    }
    // SAFETY: Standard top-level EnumWindows scan.
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(0));
    }
}

/// `wParam` values posted to the target window.
pub const VOLUME_UP: usize = 1;
pub const VOLUME_DOWN: usize = 2;
pub const VOLUME_MUTE: usize = 3;
pub const CAPS_LOCK_ON: usize = 4;
pub const CAPS_LOCK_OFF: usize = 5;

thread_local! {
    static TARGET: RefCell<(isize, u32)> = const { RefCell::new((0, 0)) };
}

fn volume_action(vk: u16) -> Option<usize> {
    if vk == VK_VOLUME_UP.0 {
        Some(VOLUME_UP)
    } else if vk == VK_VOLUME_DOWN.0 {
        Some(VOLUME_DOWN)
    } else if vk == VK_VOLUME_MUTE.0 {
        Some(VOLUME_MUTE)
    } else {
        None
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: For WH_KEYBOARD_LL with HC_ACTION, lparam points to KBDLLHOOKSTRUCT.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = event.vkCode as u16;
        let msg = wparam.0 as u32;
        let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let released = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        // Observe Caps Lock without blocking it so Windows toggles state normally.
        if vk == VK_CAPITAL.0 {
            if pressed && !CAPS_HELD.swap(true, Ordering::AcqRel) {
                if WATCH_CAPS_LOCK.load(Ordering::Acquire) {
                    // Arm OEM OSD suppression BEFORE passing the key down so
                    // non-UIAccess OEM utilities are hidden on their first frame.
                    arm_oem_osd_suppress(OEM_SUPPRESS_WINDOW);
                    // In WH_KEYBOARD_LL, GetKeyState reflects the state BEFORE this keydown toggles it.
                    let was_on = unsafe { (GetKeyState(i32::from(VK_CAPITAL.0)) & 1) != 0 };
                    let action = if !was_on { CAPS_LOCK_ON } else { CAPS_LOCK_OFF };
                    let (window, message) = TARGET.with_borrow(|t| *t);
                    if window != 0 {
                        // SAFETY: Posting to the watching window, which may already be gone.
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(window as *mut _)),
                                message,
                                WPARAM(action),
                                LPARAM(0),
                            );
                        }
                    }
                }
            } else if released {
                CAPS_HELD.store(false, Ordering::Release);
            }
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }

        // Do not skip LLKHF_INJECTED: laptop Fn-key daemons (e.g. Lenovo Hotkeys)
        // often inject VK_VOLUME_* events, and Muelle never injects them itself.
        if INTERCEPT_VOLUME_KEYS.load(Ordering::Acquire)
            && let Some(action) = volume_action(vk)
        {
            if pressed {
                arm_oem_osd_suppress(OEM_SUPPRESS_WINDOW);
                let (window, message) = TARGET.with_borrow(|t| *t);
                if window != 0 {
                    // SAFETY: Posting to the watching window, which may already be gone.
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(window as *mut _)),
                            message,
                            WPARAM(action),
                            LPARAM(0),
                        );
                    }
                }
                return LRESULT(1);
            }
            if released {
                return LRESULT(1);
            }
        }
    }
    // SAFETY: Pass every other event untouched.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Active volume-key hook on its own thread. Dropping it restores Windows' own
/// volume flyout immediately.
pub struct OsdKeys {
    thread: u32,
    join: Option<JoinHandle<()>>,
}

impl OsdKeys {
    #[must_use]
    pub fn new(window: isize, message: u32) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let join = std::thread::Builder::new()
            .name("muelle-osd-keys".into())
            .spawn(move || {
                crate::power::set_thread_efficiency(false);
                // Ensure this thread has a message queue before signalling ready.
                let mut msg = MSG::default();
                // SAFETY: Peeks the thread's own queue to create it and elevates
                // priority so heavy games never delay keyboard delivery.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                }
                TARGET.with_borrow_mut(|t| *t = (window, message));
                // SAFETY: Installs a low-level keyboard hook on this thread.
                let installed = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) };
                let Ok(handle) = installed else {
                    let _ = tx.send(None);
                    return;
                };
                // SAFETY: Returns this thread's identifier.
                let id = unsafe { GetCurrentThreadId() };
                let _ = tx.send(Some(id));
                // SAFETY: Standard Win32 message loop for the hook thread.
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
                    let _ = UnhookWindowsHookEx(handle);
                }
                TARGET.with_borrow_mut(|t| *t = (0, 0));
            })
            .ok()?;

        let thread = rx.recv().ok().flatten()?;
        Some(Self {
            thread,
            join: Some(join),
        })
    }
}

impl Drop for OsdKeys {
    fn drop(&mut self) {
        // SAFETY: Posts WM_QUIT to our hook thread so its loop exits and unhooks.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_only_volume_virtual_keys() {
        assert_eq!(volume_action(VK_VOLUME_UP.0), Some(VOLUME_UP));
        assert_eq!(volume_action(VK_VOLUME_DOWN.0), Some(VOLUME_DOWN));
        assert_eq!(volume_action(VK_VOLUME_MUTE.0), Some(VOLUME_MUTE));
        assert_eq!(volume_action(0x41), None); // 'A'
    }

    #[test]
    fn recognizes_thinkpad_logitech_and_oem_osd_processes() {
        for exe in [
            "tposd.exe",
            "tposdsvc.exe",
            "tpnumlkd.exe",
            "shtctky.exe",
            "fnhotkeywidget.exe",
            "lenovoutilityui.exe",
            "logioptionsplus_agent.exe",
            "quickset.exe",
            "hposd.exe",
            "asusosd.exe",
            "capslockosd.exe",
        ] {
            assert!(is_oem_osd_exe(exe), "expected {exe} to be recognized");
        }
        for exe in ["explorer.exe", "muelle.exe", "chrome.exe"] {
            assert!(!is_oem_osd_exe(exe), "unexpected match for {exe}");
        }
    }
}
