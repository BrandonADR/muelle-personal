//! Enumerating and invoking hidden background tray icons (the `^` / overflow
//! chevron) for Muelle's custom glass hidden-icons panel on both Windows 10
//! and Windows 11.
//!
//! - **Windows 10**: reads `NotifyIconOverflowWindow` -> `ToolbarWindow32`
//!   buttons cleanly via `ReadProcessMemory` on `explorer.exe` (same Medium IL),
//!   extracts icons via `HICON` or the owner executable, and dispatches native
//!   tray callback messages for left-click, double-click, and right-click.
//! - **Windows 11**: queries `TopLevelWindowForOverflowXamlIsland` via UI
//!   Automation (`NotifyItemIcon`), pairs icons with `HKCU\Control Panel\NotifyIconSettings`
//!   cached snapshots / executable icons, and invokes `Invoke()` / `ShowContextMenu()`.

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_ROUTINE_FLAGS, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION,
    PROCESS_VM_READ, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationElement3, IUIAutomationInvokePattern,
    TreeScope_Descendants, UIA_AutomationIdPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_NamePropertyId,
};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowExW, FindWindowW, GUI_INMENUMODE,
    GUI_POPUPMENUMODE, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetCursorPos, GetForegroundWindow,
    GetGUIThreadInfo, GetWindowLongPtrW, GetWindowThreadProcessId, HICON, IsWindow,
    IsWindowVisible, PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow,
    WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_USER, WS_CAPTION, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};
use windows::core::{GUID, Interface, PCWSTR, PWSTR, w};

use crate::icons::IconImage;

const TB_GETBUTTON: u32 = WM_USER + 23;
const TB_BUTTONCOUNT: u32 = WM_USER + 24;
const TB_GETBUTTONTEXTW: u32 = WM_USER + 75;
const TBSTATE_HIDDEN: u8 = 0x08;
const NIN_SELECT: u32 = WM_USER;

/// Click action dispatched to a hidden tray icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayClick {
    Left,
    DoubleLeft,
    Right,
}

/// How to activate a specific hidden tray icon.
#[derive(Clone, Debug)]
pub enum TrayTarget {
    Win10 {
        hwnd: isize,
        uid: u32,
        callback_message: u32,
        version: u32,
    },
    Win11 {
        name: String,
    },
}

/// A live hidden tray icon shown in Muelle's custom overflow glass panel.
#[derive(Clone)]
pub struct TrayApp {
    pub name: String,
    pub exe_path: Option<String>,
    pub icon: Option<IconImage>,
    pub target: TrayTarget,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TbButton64 {
    i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    fs_style: u8,
    b_reserved: [u8; 6],
    dw_data: usize,
    i_string: isize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TrayData64 {
    hwnd: usize,
    uid: u32,
    callback_message: u32,
    reserved: [u32; 2],
    hicon: usize,
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Single owner of this Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct RemoteAlloc {
    process: HANDLE,
    ptr: *mut c_void,
}
impl Drop for RemoteAlloc {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Frees memory allocated by VirtualAllocEx in `process`.
            unsafe {
                let _ = VirtualFreeEx(self.process, self.ptr, 0, MEM_RELEASE);
            }
        }
    }
}

fn process_exe_path(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: Standard read-only PID lookup on a live window handle.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    // SAFETY: Opens process with minimal query-only access; closed by OwnedHandle.
    let handle =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? });
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    // SAFETY: Bounded UTF-16 buffer for process image path.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    if !ok || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

fn fallback_name_from_exe(exe: Option<&str>) -> String {
    let Some(path) = exe else {
        return String::from("App");
    };
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .to_owned()
}

fn send_timeout(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<usize> {
    let mut result = 0usize;
    // SAFETY: Bounded non-blocking message send with 400ms timeout.
    let ok = unsafe {
        SendMessageTimeoutW(hwnd, msg, w, l, SMTO_ABORTIFHUNG, 400, Some(&mut result)).0 != 0
    };
    ok.then_some(result)
}

fn list_win10_overflow() -> Vec<TrayApp> {
    // SAFETY: Read-only window lookups on Explorer's overflow toolbar.
    let toolbar = unsafe {
        let Ok(overflow) = FindWindowW(w!("NotifyIconOverflowWindow"), None) else {
            return Vec::new();
        };
        let Ok(tb) = FindWindowExW(Some(overflow), None, w!("ToolbarWindow32"), None) else {
            return Vec::new();
        };
        tb
    };
    let Some(count) = send_timeout(toolbar, TB_BUTTONCOUNT, WPARAM(0), LPARAM(0)) else {
        return Vec::new();
    };
    let count = count.min(64);
    if count == 0 {
        return Vec::new();
    }

    let mut explorer_pid = 0u32;
    // SAFETY: Standard PID query on Explorer's toolbar window.
    unsafe {
        GetWindowThreadProcessId(toolbar, Some(&mut explorer_pid));
    }
    if explorer_pid == 0 {
        return Vec::new();
    }
    // SAFETY: Opens explorer.exe (same Medium IL) to read TBBUTTON/TRAYDATA.
    let process =
        match unsafe { OpenProcess(PROCESS_VM_OPERATION | PROCESS_VM_READ, false, explorer_pid) } {
            Ok(h) => OwnedHandle(h),
            Err(_) => return Vec::new(),
        };

    let alloc_size = size_of::<TbButton64>().max(512);
    // SAFETY: Allocates a small temporary buffer in Explorer for TB_GETBUTTON/TB_GETBUTTONTEXTW.
    let remote_ptr = unsafe {
        VirtualAllocEx(
            process.0,
            None,
            alloc_size,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote_ptr.is_null() {
        return Vec::new();
    }
    let _remote = RemoteAlloc {
        process: process.0,
        ptr: remote_ptr,
    };

    let mut apps = Vec::with_capacity(count);
    let mut seen = HashSet::new();

    for index in 0..count {
        if send_timeout(
            toolbar,
            TB_GETBUTTON,
            WPARAM(index),
            LPARAM(remote_ptr as isize),
        )
        .is_none()
        {
            continue;
        }
        let mut button = TbButton64::default();
        // SAFETY: Reads fixed-size TbButton64 from Explorer's remote buffer.
        let read_btn = unsafe {
            ReadProcessMemory(
                process.0,
                remote_ptr,
                (&raw mut button).cast(),
                size_of::<TbButton64>(),
                None,
            )
            .is_ok()
        };
        if !read_btn || (button.fs_state & TBSTATE_HIDDEN) != 0 || button.dw_data == 0 {
            continue;
        }

        let mut data = TrayData64::default();
        // SAFETY: Reads fixed-size TrayData64 from button.dw_data in Explorer.
        let read_data = unsafe {
            ReadProcessMemory(
                process.0,
                button.dw_data as *const c_void,
                (&raw mut data).cast(),
                size_of::<TrayData64>(),
                None,
            )
            .is_ok()
        };
        if !read_data || data.hwnd == 0 {
            continue;
        }
        let owner_hwnd = HWND(data.hwnd as *mut c_void);
        // SAFETY: Verifies the tray icon's owner window still exists.
        if !unsafe { IsWindow(Some(owner_hwnd)) }.as_bool() {
            continue;
        }
        if !seen.insert((data.hwnd, data.uid)) {
            continue;
        }

        // Read tooltip text via TB_GETBUTTONTEXTW, falling back to i_string.
        let mut tooltip = String::new();
        if let Some(chars) = send_timeout(
            toolbar,
            TB_GETBUTTONTEXTW,
            WPARAM(button.id_command as usize),
            LPARAM(remote_ptr as isize),
        ) && chars > 0
            && chars < 256
        {
            let mut wbuf = [0u16; 256];
            let byte_len = (chars + 1).min(256) * 2;
            // SAFETY: Reads UTF-16 tooltip string from our remote buffer.
            if unsafe {
                ReadProcessMemory(
                    process.0,
                    remote_ptr,
                    wbuf.as_mut_ptr().cast(),
                    byte_len,
                    None,
                )
                .is_ok()
            } {
                let nul = wbuf.iter().position(|&c| c == 0).unwrap_or(chars.min(255));
                tooltip = String::from_utf16_lossy(&wbuf[..nul]).trim().to_owned();
            }
        }
        if tooltip.is_empty() && button.i_string > 0 {
            let mut wbuf = [0u16; 256];
            // SAFETY: Best-effort read of Explorer's iString UTF-16 buffer.
            if unsafe {
                ReadProcessMemory(
                    process.0,
                    button.i_string as *const c_void,
                    wbuf.as_mut_ptr().cast(),
                    wbuf.len() * 2,
                    None,
                )
                .is_ok()
            } {
                let nul = wbuf.iter().position(|&c| c == 0).unwrap_or(wbuf.len());
                tooltip = String::from_utf16_lossy(&wbuf[..nul]).trim().to_owned();
            }
        }

        let exe_path = process_exe_path(owner_hwnd);
        let name = if tooltip.is_empty() {
            fallback_name_from_exe(exe_path.as_deref())
        } else {
            tooltip.lines().next().unwrap_or(&tooltip).trim().to_owned()
        };

        let icon = (data.hicon != 0)
            .then(|| crate::icons::icon_image(HICON(data.hicon as *mut c_void)))
            .flatten()
            .or_else(|| {
                exe_path
                    .as_deref()
                    .and_then(|p| crate::icons::load_icon(p, 48).ok())
            });

        apps.push(TrayApp {
            name,
            exe_path,
            icon,
            target: TrayTarget::Win10 {
                hwnd: data.hwnd as isize,
                uid: data.uid,
                callback_message: data.callback_message,
                version: data.reserved[1],
            },
        });
    }

    apps
}

// ---------------------------------------------------------------------------
// Windows 11: TopLevelWindowForOverflowXamlIsland (UIA) + NotifyIconSettings
// ---------------------------------------------------------------------------

struct RegKeyGuard(HKEY);
impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        // SAFETY: Single owner of this HKEY.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn reg_bytes(key: HKEY, name: PCWSTR, kind: REG_ROUTINE_FLAGS, limit: usize) -> Option<Vec<u8>> {
    let mut size = 0u32;
    // SAFETY: Bounded two-step RegGetValueW query.
    unsafe {
        RegGetValueW(key, None, name, kind, None, None, Some(&mut size))
            .ok()
            .ok()?;
        if size == 0 || size as usize > limit {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        RegGetValueW(
            key,
            None,
            name,
            kind,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        buf.truncate(size as usize);
        Some(buf)
    }
}

fn reg_string(key: HKEY, name: PCWSTR) -> Option<String> {
    let data = reg_bytes(key, name, RRF_RT_REG_SZ, 4096)?;
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16(&units).ok()
}

fn reg_dword(key: HKEY, name: PCWSTR) -> Option<u32> {
    let data = reg_bytes(key, name, RRF_RT_REG_DWORD, 4)?;
    Some(u32::from_le_bytes(data.try_into().ok()?))
}

fn expand_known_folder(text: String) -> Option<PathBuf> {
    if text.starts_with('{') {
        let end = text.find('}')?;
        let guid = GUID::try_from(&text[1..end]).ok()?;
        // SAFETY: Known folder string is freed with CoTaskMemFree.
        let prefix = unsafe {
            let path = SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None).ok()?;
            let result = path.to_string().ok();
            CoTaskMemFree(Some(path.0.cast()));
            result?
        };
        Some(PathBuf::from(prefix).join(text[end + 1..].trim_start_matches(['\\', '/'])))
    } else {
        Some(PathBuf::from(text))
    }
}

struct Win11RegRecord {
    tooltip: String,
    exe_path: Option<String>,
    promoted: bool,
}

fn read_win11_registry() -> Vec<Win11RegRecord> {
    let mut root = HKEY::default();
    // SAFETY: Read-only enumeration of HKCU\Control Panel\NotifyIconSettings.
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\NotifyIconSettings"),
            None,
            KEY_READ,
            &mut root,
        )
    }
    .is_err()
    {
        return Vec::new();
    }
    let root = RegKeyGuard(root);
    let mut out = Vec::new();
    for index in 0..512u32 {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        // SAFETY: Bounded subkey enumeration.
        if unsafe {
            RegEnumKeyExW(
                root.0,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        }
        .is_err()
        {
            break;
        }
        let mut key = HKEY::default();
        if unsafe { RegOpenKeyExW(root.0, PCWSTR(name.as_ptr()), None, KEY_READ, &mut key) }
            .is_err()
        {
            continue;
        }
        let key = RegKeyGuard(key);
        let promoted = reg_dword(key.0, w!("IsPromoted")).unwrap_or(0) != 0;
        let tooltip = reg_string(key.0, w!("InitialTooltip")).unwrap_or_default();
        let exe_path = reg_string(key.0, w!("ExecutablePath"))
            .and_then(expand_known_folder)
            .map(|p| p.to_string_lossy().into_owned());
        // Check if IconSnapshot exists only to prefer records that actually have icons.
        let _has_snap = reg_bytes(key.0, w!("IconSnapshot"), RRF_RT_REG_BINARY, 16).is_some();
        out.push(Win11RegRecord {
            tooltip,
            exe_path,
            promoted,
        });
    }
    out
}

fn list_win11_overflow() -> Vec<TrayApp> {
    // SAFETY: Initializes COM MTA on the caller (worker thread) and balances with CoUninitialize.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let result = (|| -> Option<Vec<TrayApp>> {
        // SAFETY: Read-only UIA queries on Windows 11's overflow island window.
        unsafe {
            let overflow = FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None).ok()?;
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            let _ = automation.SetConnectionTimeout(600);
            let _ = automation.SetTransactionTimeout(600);
            let root = automation.ElementFromHandle(overflow).ok()?;
            let cache = automation.CreateCacheRequest().ok()?;
            let _ = cache.AddProperty(UIA_NamePropertyId);
            let _ = cache.AddProperty(UIA_IsEnabledPropertyId);
            let condition = automation
                .CreatePropertyCondition(UIA_AutomationIdPropertyId, &"NotifyItemIcon".into())
                .ok()?;
            let nodes = root
                .FindAllBuildCache(TreeScope_Descendants, &condition, &cache)
                .ok()?;
            let len = nodes.Length().ok()?.min(64);
            if len == 0 {
                return None;
            }
            let reg = read_win11_registry();
            let mut apps = Vec::with_capacity(len as usize);
            let mut seen = HashSet::new();
            for i in 0..len {
                let Ok(el) = nodes.GetElement(i) else {
                    continue;
                };
                if !el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true) {
                    continue;
                }
                let raw_name = el
                    .CachedName()
                    .map(|s| s.to_string())
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if raw_name.is_empty() || !seen.insert(raw_name.clone()) {
                    continue;
                }
                let name_lower = raw_name.to_lowercase();
                let matched_exe = reg
                    .iter()
                    .filter(|r| !r.promoted)
                    .find(|r| {
                        !r.tooltip.is_empty()
                            && (r.tooltip.to_lowercase().contains(&name_lower)
                                || name_lower.contains(&r.tooltip.to_lowercase()))
                    })
                    .or_else(|| {
                        reg.iter().find(|r| {
                            !r.tooltip.is_empty()
                                && (r.tooltip.to_lowercase().contains(&name_lower)
                                    || name_lower.contains(&r.tooltip.to_lowercase()))
                        })
                    })
                    .and_then(|r| r.exe_path.clone());
                let icon = matched_exe
                    .as_deref()
                    .and_then(|p| crate::icons::load_icon(p, 48).ok());
                apps.push(TrayApp {
                    name: raw_name
                        .lines()
                        .next()
                        .unwrap_or(&raw_name)
                        .trim()
                        .to_owned(),
                    exe_path: matched_exe,
                    icon,
                    target: TrayTarget::Win11 { name: raw_name },
                });
            }
            Some(apps)
        }
    })();
    if com_ok {
        // SAFETY: Balances the CoInitializeEx above on this thread.
        unsafe {
            CoUninitialize();
        }
    }
    result.unwrap_or_default()
}

/// Lists all currently hidden background tray icons (Windows 10 and Windows 11).
/// Should be called off the UI thread when refreshing the panel.
#[must_use]
pub fn list_hidden_icons() -> Vec<TrayApp> {
    if crate::system::is_windows_11() {
        let win11 = list_win11_overflow();
        if !win11.is_empty() {
            return win11;
        }
    }
    list_win10_overflow()
}

fn post_tray_msg(hwnd: HWND, callback: u32, uid: u32, version: u32, msg: u32, pt: POINT) {
    // SAFETY: Posts a standard NOTIFYICONDATA v3 or v4 callback message to the icon owner.
    unsafe {
        if version >= 4 {
            let wp = ((pt.y as i16 as u16 as usize) << 16) | (pt.x as i16 as u16 as usize);
            let lp = ((uid as u16 as isize) << 16) | (msg as u16 as isize);
            let _ = PostMessageW(Some(hwnd), callback, WPARAM(wp), LPARAM(lp));
        } else {
            let _ = PostMessageW(
                Some(hwnd),
                callback,
                WPARAM(uid as usize),
                LPARAM(msg as isize),
            );
        }
    }
}

/// Returns `true` if a native Win32 popup menu, an owner-thread menu loop,
/// or a custom borderless/topmost popup menu (Qt, Electron, WPF, XAML) from
/// the invoked tray app's process is currently open.
#[must_use]
pub fn is_popup_menu_open(target: &TrayTarget) -> bool {
    // SAFETY: Read-only Win32 menu and foreground window queries.
    unsafe {
        if let Ok(menu) = FindWindowW(w!("#32768"), None)
            && IsWindowVisible(menu).as_bool()
        {
            return true;
        }
        if let TrayTarget::Win10 { hwnd, .. } = target {
            let hwnd = HWND(*hwnd as *mut c_void);
            let mut target_pid = 0u32;
            let tid = GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
            if tid != 0 {
                let mut info = GUITHREADINFO {
                    cbSize: size_of::<GUITHREADINFO>() as u32,
                    ..Default::default()
                };
                if GetGUIThreadInfo(tid, &mut info).is_ok()
                    && (info.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0)) != 0
                {
                    return true;
                }
            }
            if target_pid != 0 {
                let fg = GetForegroundWindow();
                if !fg.is_invalid() && IsWindowVisible(fg).as_bool() {
                    let mut fg_pid = 0u32;
                    GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                    if fg_pid == target_pid {
                        let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
                        let ex = GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32;
                        if (style & WS_CAPTION.0) == 0
                            || (ex & (WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0)) != 0
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Dispatches a left-click, double-click, or right-click to a hidden tray icon.
pub fn invoke_icon(target: &TrayTarget, click: TrayClick) {
    match target {
        TrayTarget::Win10 {
            hwnd,
            uid,
            callback_message,
            version,
        } => {
            let hwnd = HWND(*hwnd as *mut c_void);
            let mut pt = POINT::default();
            // SAFETY: Verifies window validity and posts standard tray notification messages.
            unsafe {
                if !IsWindow(Some(hwnd)).as_bool() {
                    return;
                }
                let _ = GetCursorPos(&mut pt);
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let _ = SetForegroundWindow(hwnd);
            }
            match click {
                TrayClick::Left => {
                    post_tray_msg(hwnd, *callback_message, *uid, *version, WM_LBUTTONDOWN, pt);
                    post_tray_msg(hwnd, *callback_message, *uid, *version, WM_LBUTTONUP, pt);
                    if *version >= 4 {
                        post_tray_msg(hwnd, *callback_message, *uid, *version, NIN_SELECT, pt);
                    }
                }
                TrayClick::DoubleLeft => {
                    post_tray_msg(
                        hwnd,
                        *callback_message,
                        *uid,
                        *version,
                        WM_LBUTTONDBLCLK,
                        pt,
                    );
                }
                TrayClick::Right => {
                    post_tray_msg(hwnd, *callback_message, *uid, *version, WM_RBUTTONDOWN, pt);
                    post_tray_msg(hwnd, *callback_message, *uid, *version, WM_RBUTTONUP, pt);
                    post_tray_msg(hwnd, *callback_message, *uid, *version, WM_CONTEXTMENU, pt);
                }
            }
        }
        TrayTarget::Win11 { name } => {
            let name = name.clone();
            let _ = std::thread::Builder::new()
                .name("muelle-tray-invoke".into())
                .spawn(move || {
                    // SAFETY: MTA COM lifetime for this short-lived invocation thread.
                    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                    unsafe {
                        if let Ok(overflow) =
                            FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None)
                            && let Ok(automation) = CoCreateInstance::<_, IUIAutomation2>(
                                &CUIAutomation8,
                                None,
                                CLSCTX_INPROC_SERVER,
                            )
                        {
                            let _ = automation.SetConnectionTimeout(600);
                            let _ = automation.SetTransactionTimeout(600);
                            if let Ok(root) = automation.ElementFromHandle(overflow)
                                && let Ok(cond) = automation.CreatePropertyCondition(
                                    UIA_AutomationIdPropertyId,
                                    &"NotifyItemIcon".into(),
                                )
                                && let Ok(nodes) = root.FindAll(TreeScope_Descendants, &cond)
                                && let Ok(len) = nodes.Length()
                            {
                                for i in 0..len.min(64) {
                                    let Ok(el) = nodes.GetElement(i) else {
                                        continue;
                                    };
                                    let el_name = el
                                        .CurrentName()
                                        .map(|s| s.to_string())
                                        .unwrap_or_default()
                                        .trim()
                                        .to_owned();
                                    if el_name == name {
                                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                                        if click == TrayClick::Right {
                                            if let Ok(el3) = el.cast::<IUIAutomationElement3>() {
                                                let _ = el3.ShowContextMenu();
                                            }
                                        } else if let Ok(inv) = el
                                            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(
                                                UIA_InvokePatternId,
                                            )
                                        {
                                            let _ = inv.Invoke();
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    if com_ok {
                        unsafe {
                            CoUninitialize();
                        }
                    }
                });
        }
    }
}
