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

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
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
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_VM_OPERATION, PROCESS_VM_READ, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationElement3,
    IUIAutomationInvokePattern, TreeScope_Descendants, UIA_AutomationIdPropertyId,
    UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_InvokePatternId,
};
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, EnumChildWindows, FindWindowExW, FindWindowW,
    GUI_INMENUMODE, GUI_POPUPMENUMODE, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetClassNameW,
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, HICON, IsWindow, IsWindowVisible, LWA_ALPHA, PostMessageW,
    SMTO_ABORTIFHUNG, SW_HIDE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW,
    SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_USER, WS_CAPTION, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, GUID, Interface, PCWSTR, PWSTR, w};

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
        exe_path: Option<String>,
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

fn reg_value_size(key: HKEY, name: PCWSTR, kind: REG_ROUTINE_FLAGS) -> u32 {
    let mut size = 0u32;
    // SAFETY: Read-only size query via RegGetValueW with null output buffer.
    let ok = unsafe {
        RegGetValueW(key, None, name, kind, None, None, Some(&mut size))
            .ok()
            .is_ok()
    };
    if ok { size } else { 0 }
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

fn strip_bidi(text: &str) -> String {
    text.chars()
        .filter(|&c| {
            !matches!(
                c,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn norm_alnum(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn meaningful_tokens(text: &str) -> Vec<String> {
    const NOISE: &[&str] = &[
        "app", "bin", "client", "desktop", "exe", "helper", "host", "launcher", "root", "service",
        "systray", "tray", "updater", "win", "win32", "win64", "x64", "x86",
    ];
    let mut tokens = Vec::new();
    for part in text.split(|c: char| !c.is_alphanumeric()) {
        let lower = part.to_lowercase();
        let trimmed = lower.trim_end_matches(|c: char| c.is_ascii_digit());
        for candidate in [lower.as_str(), trimmed] {
            if candidate.len() >= 3
                && !NOISE.contains(&candidate)
                && !tokens.iter().any(|t: &String| t == candidate)
            {
                tokens.push(candidate.to_owned());
            }
        }
    }
    tokens
}

struct Win11RegRecord {
    subkey: String,
    tooltip: String,
    tooltip_alnum: String,
    exe_path: Option<String>,
    exe_exists: bool,
    exe_stem: Option<String>,
    parent_name: Option<String>,
    has_snapshot: bool,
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
        let subkey = String::from_utf16_lossy(&name[..len as usize]);
        let mut key = HKEY::default();
        if unsafe { RegOpenKeyExW(root.0, PCWSTR(name.as_ptr()), None, KEY_READ, &mut key) }
            .is_err()
        {
            continue;
        }
        let key = RegKeyGuard(key);
        let promoted = reg_dword(key.0, w!("IsPromoted")).unwrap_or(0) != 0;
        let tooltip = reg_string(key.0, w!("InitialTooltip"))
            .map(|s| strip_bidi(&s))
            .unwrap_or_default();
        let tooltip_alnum = norm_alnum(&tooltip);
        let exe_path = reg_string(key.0, w!("ExecutablePath"))
            .and_then(expand_known_folder)
            .map(|p| p.to_string_lossy().into_owned());
        let exe_exists = exe_path.as_deref().is_some_and(|p| Path::new(p).exists());
        let exe_stem = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(|s| s.to_str())
            .map(str::to_lowercase);
        let parent_name = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).parent())
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_lowercase);
        let has_snapshot = reg_value_size(key.0, w!("IconSnapshot"), RRF_RT_REG_BINARY) > 8;
        out.push(Win11RegRecord {
            subkey,
            tooltip,
            tooltip_alnum,
            exe_path,
            exe_exists,
            exe_stem,
            parent_name,
            has_snapshot,
            promoted,
        });
    }
    out
}

/// Decodes Windows 11's cached `IconSnapshot` PNG from `NotifyIconSettings\<subkey>`.
fn read_win11_snapshot(subkey: &str) -> Option<IconImage> {
    let full = format!("Control Panel\\NotifyIconSettings\\{subkey}");
    let wide: Vec<u16> = full.encode_utf16().chain(std::iter::once(0)).collect();
    let mut key = HKEY::default();
    // SAFETY: Read-only open of a specific NotifyIconSettings subkey.
    unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(wide.as_ptr()),
            None,
            KEY_READ,
            &mut key,
        )
        .ok()
        .ok()?;
    }
    let key = RegKeyGuard(key);
    let bytes = reg_bytes(key.0, w!("IconSnapshot"), RRF_RT_REG_BINARY, 512 * 1024)?;
    crate::imagery::decode(&bytes, 48, 4096 * 4096)
}

/// Collects Windows 11 XAML Island child bridge HWNDs before the host window itself.
/// On Windows 11 22H2/23H2/24H2, UIA queries on `TopLevelWindowForOverflowXamlIsland`
/// often miss descendants unless queried directly on its `DesktopWindowContentBridge` child.
fn collect_xaml_roots(host: HWND) -> Vec<HWND> {
    unsafe extern "system" fn collect_bridge(window: HWND, data: LPARAM) -> BOOL {
        // SAFETY: `data` points to the stack-local `Vec<isize>`.
        let result = unsafe { &mut *(data.0 as *mut Vec<isize>) };
        let mut class = [0u16; 128];
        let len = unsafe { GetClassNameW(window, &mut class) } as usize;
        if matches!(
            String::from_utf16_lossy(&class[..len]).as_str(),
            "Windows.UI.Composition.DesktopWindowContentBridge"
                | "Windows.UI.Input.InputSite.WindowClass"
        ) {
            result.push(window.0 as isize);
        }
        BOOL::from(result.len() < 8)
    }

    let mut raw = Vec::<isize>::new();
    // SAFETY: Enumerates child windows of Explorer's XAML host.
    unsafe {
        let _ = EnumChildWindows(
            Some(host),
            Some(collect_bridge),
            LPARAM((&raw mut raw) as isize),
        );
    }
    raw.push(host.0 as isize);
    raw.into_iter().map(|h| HWND(h as *mut c_void)).collect()
}

/// Finds overflow icon UIA elements inside `TopLevelWindowForOverflowXamlIsland`,
/// searching XAML bridge children first and falling back to Button control type
/// for Windows 11 24H2+ builds where `AutomationId` may vary.
unsafe fn query_win11_overflow_elements(
    automation: &IUIAutomation2,
    overflow: HWND,
) -> Vec<IUIAutomationElement> {
    let mut out = Vec::new();
    let Ok(cond_notify) = (unsafe {
        automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"NotifyItemIcon".into())
    }) else {
        return out;
    };
    let cond_button = unsafe {
        automation
            .CreatePropertyCondition(UIA_ControlTypePropertyId, &UIA_ButtonControlTypeId.0.into())
            .ok()
    };

    for hwnd in collect_xaml_roots(overflow) {
        let Ok(root) = (unsafe { automation.ElementFromHandle(hwnd) }) else {
            continue;
        };
        if let Ok(nodes) = unsafe { root.FindAll(TreeScope_Descendants, &cond_notify) }
            && let Ok(len) = unsafe { nodes.Length() }
            && len > 0
        {
            for i in 0..len.min(64) {
                if let Ok(el) = unsafe { nodes.GetElement(i) } {
                    out.push(el);
                }
            }
            return out;
        }
        if let Some(ref cond) = cond_button
            && let Ok(nodes) = unsafe { root.FindAll(TreeScope_Descendants, cond) }
            && let Ok(len) = unsafe { nodes.Length() }
            && len > 0
        {
            for i in 0..len.min(64) {
                if let Ok(el) = unsafe { nodes.GetElement(i) } {
                    out.push(el);
                }
            }
            return out;
        }
    }
    out
}

/// Temporarily makes `TopLevelWindowForOverflowXamlIsland` completely transparent
/// while priming its lazy XAML tree, and always restores its original style/alpha.
struct OverflowVeil {
    hwnd: HWND,
    prev_ex: isize,
}

impl OverflowVeil {
    fn apply(hwnd: HWND) -> Self {
        // SAFETY: Applies temporary alpha=0 veil to Explorer's overflow window; restored in Drop.
        let prev_ex = unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if (ex as u32 & WS_EX_LAYERED.0) == 0 {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as isize);
            }
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            ex
        };
        Self { hwnd, prev_ex }
    }
}

impl Drop for OverflowVeil {
    fn drop(&mut self) {
        // SAFETY: Restores Explorer's overflow window alpha and extended style.
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), 255, LWA_ALPHA);
            if (self.prev_ex as u32 & WS_EX_LAYERED.0) == 0 {
                let _ = SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, self.prev_ex);
            }
        }
    }
}

/// Invokes the taskbar's `SystemTrayIcon` overflow chevron (`^`) once to force
/// Windows 11's lazy XAML `TopLevelWindowForOverflowXamlIsland` to materialize
/// its `NotifyItemIcon` buttons, while keeping it veiled so nothing flashes.
unsafe fn invoke_win11_chevron(automation: &IUIAutomation2) -> bool {
    let Ok(taskbar) = (unsafe { FindWindowW(w!("Shell_TrayWnd"), None) }) else {
        return false;
    };
    let Ok(cond) = (unsafe {
        automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"SystemTrayIcon".into())
    }) else {
        return false;
    };
    let Ok(walker) = (unsafe { automation.RawViewWalker() }) else {
        return false;
    };

    for hwnd in collect_xaml_roots(taskbar) {
        let Ok(root) = (unsafe { automation.ElementFromHandle(hwnd) }) else {
            continue;
        };
        let Ok(nodes) = (unsafe { root.FindAll(TreeScope_Descendants, &cond) }) else {
            continue;
        };
        let Ok(count) = (unsafe { nodes.Length() }) else {
            continue;
        };
        if count <= 0 {
            continue;
        }
        for i in 0..count.min(32) {
            let Ok(el) = (unsafe { nodes.GetElement(i) }) else {
                continue;
            };
            if !unsafe { el.CurrentIsEnabled() }.is_ok_and(|e| e.as_bool()) {
                continue;
            }
            let mut visited = 0u8;
            if !has_chevron_glyph(&walker, &el, 0, &mut visited) {
                continue;
            }
            if let Ok(inv) =
                unsafe { el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }
                && unsafe { inv.Invoke() }.is_ok()
            {
                return true;
            }
        }
        break;
    }
    false
}

fn has_chevron_glyph(
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    node: &IUIAutomationElement,
    depth: u8,
    visited: &mut u8,
) -> bool {
    if depth > 6 || *visited >= 24 {
        return false;
    }
    *visited += 1;
    // SAFETY: Read-only UIA property & raw tree walk on taskbar chevron.
    unsafe {
        if let Ok(name) = node.CurrentName() {
            let s = name.to_string();
            if s.contains('\u{E70E}') || s.contains('\u{E70D}') || s.contains('\u{E971}') {
                return true;
            }
        }
        let mut child = walker.GetFirstChildElement(node).ok();
        while let Some(current) = child {
            if has_chevron_glyph(walker, &current, depth + 1, visited) {
                return true;
            }
            child = walker.GetNextSiblingElement(&current).ok();
        }
    }
    false
}

fn score_win11_record(
    record: &Win11RegRecord,
    raw_lower: &str,
    first_lower: &str,
    raw_alnum: &str,
    first_alnum: &str,
) -> u32 {
    let mut tier = 0u32;

    if !record.tooltip.is_empty() {
        let tip = record.tooltip.to_lowercase();
        let tip_first = tip.lines().next().unwrap_or(&tip).trim();
        if tip == raw_lower || tip_first == first_lower {
            tier = tier.max(50);
        } else if tip.contains(first_lower) || raw_lower.contains(tip_first) {
            tier = tier.max(40);
        } else if !record.tooltip_alnum.is_empty()
            && !first_alnum.is_empty()
            && (record.tooltip_alnum.contains(first_alnum)
                || raw_alnum.contains(&record.tooltip_alnum))
        {
            tier = tier.max(38);
        }
    }

    if tier == 0
        && let Some(stem) = record.exe_stem.as_deref()
    {
        let stem_alnum = norm_alnum(stem);
        if !stem_alnum.is_empty()
            && stem_alnum.len() >= 3
            && (raw_alnum == stem_alnum
                || first_alnum == stem_alnum
                || raw_alnum.contains(&stem_alnum)
                || stem_alnum.contains(first_alnum) && first_alnum.len() >= 4)
        {
            tier = tier.max(30);
        } else if meaningful_tokens(stem)
            .iter()
            .any(|tok| raw_lower.contains(tok.as_str()) || raw_alnum.contains(tok.as_str()))
        {
            tier = tier.max(26);
        }
    }

    if tier == 0
        && let Some(parent) = record.parent_name.as_deref()
    {
        let parent_alnum = norm_alnum(parent);
        if !first_alnum.is_empty() && first_alnum.len() >= 4 && parent_alnum.contains(first_alnum) {
            tier = tier.max(22);
        } else if meaningful_tokens(parent)
            .iter()
            .any(|tok| raw_lower.contains(tok.as_str()) || raw_alnum.contains(tok.as_str()))
        {
            tier = tier.max(18);
        }
    }

    if tier == 0 {
        return 0;
    }

    let bonus = u32::from(!record.promoted) * 4
        + u32::from(record.exe_exists) * 2
        + u32::from(record.has_snapshot);
    tier + bonus
}

fn match_win11_record<'a>(
    reg: &'a [Win11RegRecord],
    raw_name: &str,
    display_names: &mut Option<Vec<Option<String>>>,
) -> Option<&'a Win11RegRecord> {
    let cleaned = strip_bidi(raw_name);
    let raw_lower = cleaned.to_lowercase();
    let first_lower = raw_lower.lines().next().unwrap_or(&raw_lower).trim();
    let raw_alnum = norm_alnum(&raw_lower);
    let first_alnum = norm_alnum(first_lower);

    let best = reg
        .iter()
        .filter_map(|r| {
            let score = score_win11_record(r, &raw_lower, first_lower, &raw_alnum, &first_alnum);
            (score > 0).then_some((score, r))
        })
        .max_by_key(|&(score, _)| score)
        .map(|(_, r)| r);
    if best.is_some() {
        return best;
    }

    // Slow fallback (only when tooltip/exe/folder didn't match): inspect file
    // version descriptions for live executables (e.g. olk.exe -> Outlook,
    // SecurityHealthSystray.exe -> Windows Security, devenv.exe -> Visual Studio).
    let names = display_names.get_or_insert_with(|| {
        reg.iter()
            .map(|r| {
                r.exe_exists
                    .then(|| r.exe_path.as_deref().map(crate::names::display_name))
                    .flatten()
                    .filter(|n| !n.is_empty())
            })
            .collect()
    });
    reg.iter()
        .zip(names.iter())
        .filter_map(|(r, dn)| {
            let dn = dn.as_deref()?;
            let dn_lower = dn.to_lowercase();
            let dn_alnum = norm_alnum(&dn_lower);
            let matched = dn_lower.contains(first_lower)
                || raw_lower.contains(&dn_lower)
                || (!dn_alnum.is_empty()
                    && !first_alnum.is_empty()
                    && (dn_alnum.contains(&first_alnum) || raw_alnum.contains(&dn_alnum)))
                || meaningful_tokens(&dn_lower)
                    .iter()
                    .any(|tok| raw_lower.contains(tok.as_str()));
            if !matched {
                return None;
            }
            let bonus = u32::from(!r.promoted) * 4
                + u32::from(r.exe_exists) * 2
                + u32::from(r.has_snapshot);
            Some((10 + bonus, r))
        })
        .max_by_key(|&(score, _)| score)
        .map(|(_, r)| r)
}

/// Snapshot of Windows 11's live `TopLevelWindowForOverflowXamlIsland` bitmap
/// captured via `PrintWindow(PW_RENDERFULLCONTENT)` so dynamic tray icons
/// (e.g. OpenVPN connected/disconnected, OBS recording, Discord badges) show
/// their real-time state instead of static registry snapshots.
struct OverflowCapture {
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

const PW_RENDERFULLCONTENT: u32 = 2;

fn capture_overflow_bitmap(overflow: HWND) -> Option<OverflowCapture> {
    let mut rect = RECT::default();
    // SAFETY: Queries window rect and captures rendered XAML island into a 32bpp DIB.
    unsafe {
        GetWindowRect(overflow, &mut rect).ok()?;
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        if !(16..=2048).contains(&w) || !(16..=2048).contains(&h) {
            return None;
        }
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp.into());
            let _ = DeleteDC(dc);
            return None;
        }
        let prev = SelectObject(dc, hbmp.into());
        let ok = PrintWindow(overflow, dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let byte_len = (w as usize) * (h as usize) * 4;
        let bgra = if ok {
            std::slice::from_raw_parts(bits.cast::<u8>(), byte_len).to_vec()
        } else {
            Vec::new()
        };
        let _ = SelectObject(dc, prev);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(dc);
        if bgra.is_empty() {
            return None;
        }
        // Reject completely blank/all-zero captures.
        if bgra
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0)
        {
            return None;
        }
        Some(OverflowCapture {
            origin_x: rect.left,
            origin_y: rect.top,
            width: w as u32,
            height: h as u32,
            bgra,
        })
    }
}

/// Removes the uniform Windows 11 overflow flyout background from a captured
/// `NotifyItemIcon` tile using border flood-fill (so interior icon pixels of
/// similar color are never punched out) and centers the tight icon in a square.
fn isolate_live_tile_icon(width: u32, height: u32, mut tile: Vec<u8>) -> Option<IconImage> {
    let w = width as usize;
    let h = height as usize;
    if w < 12 || h < 12 || tile.len() != w * h * 4 {
        return None;
    }

    // Sample the 4 corners (median per channel) to determine the flyout background
    // color robustly even if a single corner touches a border or highlight.
    let sample = |x: usize, y: usize| -> [u8; 3] {
        let o = (y * w + x) * 4;
        [tile[o], tile[o + 1], tile[o + 2]]
    };
    let corners = [
        sample(0, 0),
        sample(w - 1, 0),
        sample(0, h - 1),
        sample(w - 1, h - 1),
    ];
    let median_ch = |ch: usize| -> u8 {
        let mut v = [
            corners[0][ch],
            corners[1][ch],
            corners[2][ch],
            corners[3][ch],
        ];
        v.sort_unstable();
        ((u16::from(v[1]) + u16::from(v[2])) / 2) as u8
    };
    let bg = [median_ch(0), median_ch(1), median_ch(2)];

    let color_dist = |px: &[u8]| -> u8 {
        px[0]
            .abs_diff(bg[0])
            .max(px[1].abs_diff(bg[1]))
            .max(px[2].abs_diff(bg[2]))
    };

    // Border flood-fill (BFS) marks only exterior background pixels reachable from edges.
    const BG_TOL: u8 = 18;
    const EDGE_TOL: u8 = 42;
    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();
    let enqueue =
        |x: usize, y: usize, visited: &mut [bool], queue: &mut VecDeque<(usize, usize)>| {
            let idx = y * w + x;
            if !visited[idx] {
                let o = idx * 4;
                if color_dist(&tile[o..o + 4]) <= BG_TOL {
                    visited[idx] = true;
                    queue.push_back((x, y));
                }
            }
        };
    for x in 0..w {
        enqueue(x, 0, &mut visited, &mut queue);
        enqueue(x, h - 1, &mut visited, &mut queue);
    }
    for y in 0..h {
        enqueue(0, y, &mut visited, &mut queue);
        enqueue(w - 1, y, &mut visited, &mut queue);
    }
    while let Some((x, y)) = queue.pop_front() {
        if x > 0 {
            enqueue(x - 1, y, &mut visited, &mut queue);
        }
        if x + 1 < w {
            enqueue(x + 1, y, &mut visited, &mut queue);
        }
        if y > 0 {
            enqueue(x, y - 1, &mut visited, &mut queue);
        }
        if y + 1 < h {
            enqueue(x, y + 1, &mut visited, &mut queue);
        }
    }

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut opaque_count = 0usize;

    for y in 0..h {
        for x in 0..w {
            let idx = y * w + x;
            let o = idx * 4;
            if visited[idx] {
                tile[o..o + 4].copy_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            let touches_bg = (x > 0 && visited[idx - 1])
                || (x + 1 < w && visited[idx + 1])
                || (y > 0 && visited[idx - w])
                || (y + 1 < h && visited[idx + w]);
            let dist = color_dist(&tile[o..o + 4]);
            let alpha = if touches_bg && dist < EDGE_TOL {
                let frac = f32::from(dist.saturating_sub(BG_TOL)) / f32::from(EDGE_TOL - BG_TOL);
                (frac.clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                255
            };
            if alpha == 0 {
                tile[o..o + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else {
                // Premultiply RGB by alpha for DirectComposition.
                let a = u16::from(alpha);
                tile[o] = ((u16::from(tile[o]) * a + 127) / 255) as u8;
                tile[o + 1] = ((u16::from(tile[o + 1]) * a + 127) / 255) as u8;
                tile[o + 2] = ((u16::from(tile[o + 2]) * a + 127) / 255) as u8;
                tile[o + 3] = alpha;
                if alpha > 24 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                    opaque_count += 1;
                }
            }
        }
    }

    // Require a meaningful icon foreground (at least 16 pixels) and reject a
    // full-tile rectangle where the background failed to separate.
    if opaque_count < 16 || min_x > max_x || min_y > max_y {
        return None;
    }
    let crop_w = max_x - min_x + 1;
    let crop_h = max_y - min_y + 1;
    if crop_w >= w && crop_h >= h {
        return None;
    }
    let side = crop_w.max(crop_h);
    let pad_x = (side - crop_w) / 2;
    let pad_y = (side - crop_h) / 2;
    let mut out = vec![0u8; side * side * 4];
    for row in 0..crop_h {
        let src_start = ((min_y + row) * w + min_x) * 4;
        let dst_start = ((pad_y + row) * side + pad_x) * 4;
        out[dst_start..dst_start + crop_w * 4]
            .copy_from_slice(&tile[src_start..src_start + crop_w * 4]);
    }
    Some(IconImage {
        width: side as u32,
        height: side as u32,
        bgra: out,
    })
}

fn crop_live_icon(capture: &OverflowCapture, el: &IUIAutomationElement) -> Option<IconImage> {
    // SAFETY: Read-only UIA bounding rect query on a live element.
    let rect = unsafe { el.CurrentBoundingRectangle() }.ok()?;
    let raw_x0 = (rect.left - capture.origin_x).clamp(0, capture.width as i32) as usize;
    let raw_y0 = (rect.top - capture.origin_y).clamp(0, capture.height as i32) as usize;
    let raw_x1 = (rect.right - capture.origin_x).clamp(0, capture.width as i32) as usize;
    let raw_y1 = (rect.bottom - capture.origin_y).clamp(0, capture.height as i32) as usize;
    let raw_w = raw_x1.saturating_sub(raw_x0);
    let raw_h = raw_y1.saturating_sub(raw_y0);
    if raw_w < 16 || raw_h < 16 {
        return None;
    }
    // Inset by ~12% on each side so the crop stays strictly inside the tile's
    // background and never picks up flyout borders or adjacent tiles.
    let inset_x = (raw_w / 8).min(6);
    let inset_y = (raw_h / 8).min(6);
    let x0 = raw_x0 + inset_x;
    let y0 = raw_y0 + inset_y;
    let x1 = raw_x1 - inset_x;
    let y1 = raw_y1 - inset_y;
    let tw = x1.saturating_sub(x0);
    let th = y1.saturating_sub(y0);
    if tw < 12 || th < 12 {
        return None;
    }
    let cap_w = capture.width as usize;
    let mut tile = vec![0u8; tw * th * 4];
    for row in 0..th {
        let src = ((y0 + row) * cap_w + x0) * 4;
        let dst = row * tw * 4;
        tile[dst..dst + tw * 4].copy_from_slice(&capture.bgra[src..src + tw * 4]);
    }
    isolate_live_tile_icon(tw as u32, th as u32, tile)
}

fn extract_win11_apps(
    elements: &[IUIAutomationElement],
    live_capture: Option<&OverflowCapture>,
) -> Vec<TrayApp> {
    let reg = read_win11_registry();
    let mut display_names: Option<Vec<Option<String>>> = None;
    let mut apps = Vec::with_capacity(elements.len());
    let mut seen = HashSet::new();
    for el in elements {
        // SAFETY: Read-only UIA property queries on live overflow elements.
        unsafe {
            if !el.CurrentIsEnabled().map(|b| b.as_bool()).unwrap_or(true) {
                continue;
            }
            let raw_name = el
                .CurrentName()
                .map(|s| s.to_string())
                .unwrap_or_default()
                .trim()
                .to_owned();
            if raw_name.is_empty() || !seen.insert(raw_name.clone()) {
                continue;
            }
            let matched = match_win11_record(&reg, &raw_name, &mut display_names);
            let matched_exe = matched.and_then(|r| r.exe_path.clone());
            // Prefer the live rendered icon from Explorer's overflow XAML island
            // so dynamic tray icons (e.g. OpenVPN connected/disconnected, OBS,
            // Discord) reflect their real-time state; fall back to Windows 11's
            // cached IconSnapshot PNG and then to the executable's embedded icon.
            let icon = live_capture
                .and_then(|cap| crop_live_icon(cap, el))
                .or_else(|| {
                    matched
                        .filter(|r| r.has_snapshot)
                        .and_then(|r| read_win11_snapshot(&r.subkey))
                })
                .or_else(|| {
                    matched_exe
                        .as_deref()
                        .and_then(|p| crate::icons::load_icon(p, 48).ok())
                });
            apps.push(TrayApp {
                name: raw_name
                    .lines()
                    .next()
                    .unwrap_or(&raw_name)
                    .trim()
                    .to_owned(),
                exe_path: matched_exe.clone(),
                icon,
                target: TrayTarget::Win11 {
                    name: raw_name,
                    exe_path: matched_exe,
                },
            });
        }
    }
    apps
}

fn list_win11_overflow() -> Vec<TrayApp> {
    // SAFETY: Initializes COM MTA on the caller (worker thread) and balances with CoUninitialize.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    let result = (|| -> Option<Vec<TrayApp>> {
        // SAFETY: Read-only UIA queries on Windows 11's overflow island window.
        unsafe {
            let automation: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            let _ = automation.SetConnectionTimeout(700);
            let _ = automation.SetTransactionTimeout(700);
            let _ = automation.SetAutoSetFocus(false);

            let existing = FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None).ok();
            // If Explorer's overflow window is already visible, capture directly.
            if let Some(overflow) = existing
                && IsWindowVisible(overflow).as_bool()
            {
                let elements = query_win11_overflow_elements(&automation, overflow);
                let capture = capture_overflow_bitmap(overflow);
                let apps = extract_win11_apps(&elements, capture.as_ref());
                if !apps.is_empty() {
                    return Some(apps);
                }
            }

            // Prime Explorer's overflow XAML island invisibly (alpha=0) so it
            // materializes live `NotifyItemIcon` buttons and renders their
            // real-time dynamic icons, capture them via PrintWindow, then close.
            let mut veil = existing.map(OverflowVeil::apply);
            let mut apps = Vec::new();
            let mut overflow_hwnd = existing;
            if invoke_win11_chevron(&automation) {
                let deadline = Instant::now() + Duration::from_millis(420);
                while Instant::now() < deadline {
                    if overflow_hwnd.is_none()
                        && let Ok(h) = FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None)
                    {
                        veil = Some(OverflowVeil::apply(h));
                        overflow_hwnd = Some(h);
                    }
                    if let Some(h) = overflow_hwnd
                        && IsWindowVisible(h).as_bool()
                    {
                        let elements = query_win11_overflow_elements(&automation, h);
                        if !elements.is_empty() {
                            // Wait for Windows 11's XAML slide-up entrance animation
                            // to settle so `PrintWindow` aligns 1:1 with UIA rects.
                            std::thread::sleep(Duration::from_millis(180));
                            let capture = capture_overflow_bitmap(h);
                            apps = extract_win11_apps(&elements, capture.as_ref());
                            if !apps.is_empty() {
                                break;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                if let Some(h) = overflow_hwnd
                    && IsWindowVisible(h).as_bool()
                {
                    let _ = invoke_win11_chevron(&automation);
                    std::thread::sleep(Duration::from_millis(30));
                    if IsWindowVisible(h).as_bool() {
                        let _ = ShowWindow(h, SW_HIDE);
                    }
                }
            }
            drop(veil);
            if !apps.is_empty() {
                return Some(apps);
            }

            // Fallback: if chevron couldn't be invoked but the hidden overflow
            // window still has UIA elements, extract using registry/exe icons.
            if let Some(overflow) = overflow_hwnd {
                let elements = query_win11_overflow_elements(&automation, overflow);
                let fallback = extract_win11_apps(&elements, None);
                if !fallback.is_empty() {
                    return Some(fallback);
                }
            }
            None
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
        match target {
            TrayTarget::Win10 { hwnd, .. } => {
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
            TrayTarget::Win11 { .. } => {
                let fg = GetForegroundWindow();
                if !fg.is_invalid() && IsWindowVisible(fg).as_bool() {
                    let mut fg_pid = 0u32;
                    let fg_tid = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                    if fg_pid != 0 && fg_pid != GetCurrentProcessId() {
                        if fg_tid != 0 {
                            let mut info = GUITHREADINFO {
                                cbSize: size_of::<GUITHREADINFO>() as u32,
                                ..Default::default()
                            };
                            if GetGUIThreadInfo(fg_tid, &mut info).is_ok()
                                && (info.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0)) != 0
                            {
                                return true;
                            }
                        }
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

struct WindowPosGuard {
    hwnd: HWND,
    orig: RECT,
    moved: bool,
}

impl Drop for WindowPosGuard {
    fn drop(&mut self) {
        if self.moved {
            // SAFETY: Restores Explorer's overflow window to its original position.
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    self.orig.left,
                    self.orig.top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
}

/// Temporarily moves Windows 11's veiled overflow XAML window so the target
/// `NotifyItemIcon` sits directly under `click_pt`. That way `ShowContextMenu()`
/// sends `click_pt` (instead of the hidden taskbar's bottom-left coordinates)
/// to `NOTIFYICON_VERSION_4` tray apps.
unsafe fn align_overflow_to_cursor(
    overflow: HWND,
    el: &IUIAutomationElement,
    click_pt: POINT,
) -> WindowPosGuard {
    let mut orig = RECT::default();
    if unsafe { GetWindowRect(overflow, &mut orig) }.is_err() {
        return WindowPosGuard {
            hwnd: overflow,
            orig,
            moved: false,
        };
    }
    let (target_x, target_y) = match unsafe { el.CurrentBoundingRectangle() } {
        Ok(el_rect) if el_rect.right > el_rect.left && el_rect.bottom > el_rect.top => {
            let el_cx = (el_rect.left + el_rect.right) / 2;
            let el_cy = (el_rect.top + el_rect.bottom) / 2;
            (
                orig.left + (click_pt.x - el_cx),
                orig.top + (click_pt.y - el_cy),
            )
        }
        _ => {
            let win_w = (orig.right - orig.left).max(1);
            let win_h = (orig.bottom - orig.top).max(1);
            (click_pt.x - win_w / 2, click_pt.y - win_h / 2)
        }
    };
    let moved = unsafe {
        SetWindowPos(
            overflow,
            None,
            target_x,
            target_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .is_ok()
    };
    WindowPosGuard {
        hwnd: overflow,
        orig,
        moved,
    }
}

/// Safety net for Windows 11 apps that still open their context menu at
/// `(0, bottom)` or the hidden taskbar corner even after `overflow` is aligned.
fn reposition_stray_popup_menu(click_pt: POINT) {
    let deadline = Instant::now() + Duration::from_millis(180);
    while Instant::now() < deadline {
        // SAFETY: Read-only window queries and bounded repositioning of stray popup menus.
        let found = unsafe {
            let mut candidate: Option<HWND> = None;
            if let Ok(menu) = FindWindowW(w!("#32768"), None)
                && IsWindowVisible(menu).as_bool()
            {
                candidate = Some(menu);
            } else {
                let fg = GetForegroundWindow();
                if !fg.is_invalid() && IsWindowVisible(fg).as_bool() {
                    let mut fg_pid = 0u32;
                    GetWindowThreadProcessId(fg, Some(&mut fg_pid));
                    if fg_pid != 0 && fg_pid != GetCurrentProcessId() {
                        let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
                        let ex = GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32;
                        let looks_popup = (style & WS_CAPTION.0) == 0
                            && ((style & WS_POPUP.0) != 0
                                || (ex & (WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0)) != 0);
                        if looks_popup {
                            candidate = Some(fg);
                        }
                    }
                }
            }
            candidate
        };

        if let Some(popup) = found {
            let mut rect = RECT::default();
            // SAFETY: Reads popup rect and clamps repositioned coordinates to the monitor work area.
            if unsafe { GetWindowRect(popup, &mut rect) }.is_ok() {
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                if (40..=520).contains(&w) && (24..=720).contains(&h) {
                    let dist_x = if click_pt.x < rect.left {
                        rect.left - click_pt.x
                    } else if click_pt.x > rect.right {
                        click_pt.x - rect.right
                    } else {
                        0
                    };
                    let dist_y = if click_pt.y < rect.top {
                        rect.top - click_pt.y
                    } else if click_pt.y > rect.bottom {
                        click_pt.y - rect.bottom
                    } else {
                        0
                    };
                    if dist_x > 160 || dist_y > 160 {
                        let monitor =
                            unsafe { MonitorFromPoint(click_pt, MONITOR_DEFAULTTONEAREST) };
                        let mut info = MONITORINFO {
                            cbSize: size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        let work = if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
                            info.rcWork
                        } else {
                            RECT {
                                left: 0,
                                top: 0,
                                right: click_pt.x + w,
                                bottom: click_pt.y + h,
                            }
                        };
                        let nx = click_pt.x.clamp(work.left, (work.right - w).max(work.left));
                        let ny = if click_pt.y + h <= work.bottom {
                            click_pt.y.max(work.top)
                        } else {
                            (click_pt.y - h).clamp(work.top, (work.bottom - h).max(work.top))
                        };
                        unsafe {
                            let _ = SetWindowPos(
                                popup,
                                None,
                                nx,
                                ny,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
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
        TrayTarget::Win11 { name, exe_path } => {
            let mut click_pt = POINT::default();
            // SAFETY: Captures cursor coordinates at the exact moment of the user's click.
            unsafe {
                let _ = GetCursorPos(&mut click_pt);
            }
            let name = name.clone();
            let exe_path = exe_path.clone();
            let _ = std::thread::Builder::new()
                .name("muelle-tray-invoke".into())
                .spawn(move || {
                    // SAFETY: MTA COM lifetime for this short-lived invocation thread.
                    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                    let mut handled = false;
                    unsafe {
                        if let Ok(overflow) =
                            FindWindowW(w!("TopLevelWindowForOverflowXamlIsland"), None)
                            && let Ok(automation) = CoCreateInstance::<_, IUIAutomation2>(
                                &CUIAutomation8,
                                None,
                                CLSCTX_INPROC_SERVER,
                            )
                        {
                            let _ = automation.SetConnectionTimeout(700);
                            let _ = automation.SetTransactionTimeout(700);
                            let _ = automation.SetAutoSetFocus(false);
                            let first_line = name.lines().next().unwrap_or(&name).trim();
                            let try_dispatch = |elements: &[IUIAutomationElement],
                                                already_veiled: bool|
                             -> bool {
                                let target_el = elements
                                    .iter()
                                    .find(|el| {
                                        el.CurrentName()
                                            .map(|s| s.to_string())
                                            .unwrap_or_default()
                                            .trim()
                                            == name
                                    })
                                    .or_else(|| {
                                        elements.iter().find(|el| {
                                            let cur = el
                                                .CurrentName()
                                                .map(|s| s.to_string())
                                                .unwrap_or_default();
                                            cur.lines().next().unwrap_or(&cur).trim() == first_line
                                        })
                                    });
                                let Some(el) = target_el else {
                                    return false;
                                };
                                let _ = AllowSetForegroundWindow(ASFW_ANY);
                                if click == TrayClick::Right {
                                    let _veil =
                                        (!already_veiled).then(|| OverflowVeil::apply(overflow));
                                    let _pos = align_overflow_to_cursor(overflow, el, click_pt);
                                    let ok = el
                                        .cast::<IUIAutomationElement3>()
                                        .is_ok_and(|el3| el3.ShowContextMenu().is_ok());
                                    if ok {
                                        std::thread::sleep(Duration::from_millis(45));
                                    }
                                    ok
                                } else {
                                    el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(
                                        UIA_InvokePatternId,
                                    )
                                    .is_ok_and(|inv| inv.Invoke().is_ok())
                                }
                            };

                            let elements = query_win11_overflow_elements(&automation, overflow);
                            handled = try_dispatch(&elements, false);

                            // If Windows 11 refused Invoke/ShowContextMenu while the XAML island
                            // was hidden/collapsed, prime it invisibly and retry once.
                            if !handled {
                                let veil = OverflowVeil::apply(overflow);
                                if invoke_win11_chevron(&automation) {
                                    std::thread::sleep(Duration::from_millis(60));
                                    let fresh =
                                        query_win11_overflow_elements(&automation, overflow);
                                    handled = try_dispatch(&fresh, true);
                                    if IsWindowVisible(overflow).as_bool() {
                                        let _ = invoke_win11_chevron(&automation);
                                        std::thread::sleep(Duration::from_millis(30));
                                        if IsWindowVisible(overflow).as_bool() {
                                            let _ = ShowWindow(overflow, SW_HIDE);
                                        }
                                    }
                                }
                                drop(veil);
                            }
                        }
                    }
                    if com_ok {
                        unsafe {
                            CoUninitialize();
                        }
                    }
                    if handled && click == TrayClick::Right {
                        reposition_stray_popup_menu(click_pt);
                    }
                    if !handled
                        && click != TrayClick::Right
                        && let Some(path) = exe_path.as_deref()
                    {
                        let _ = crate::notifications::open_notification(path, &name, None);
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        subkey: &str,
        tooltip: &str,
        exe_path: &str,
        exe_exists: bool,
        has_snapshot: bool,
        promoted: bool,
    ) -> Win11RegRecord {
        let exe_stem = Path::new(exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_lowercase);
        let parent_name = Path::new(exe_path)
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(str::to_lowercase);
        let tooltip = strip_bidi(tooltip);
        let tooltip_alnum = norm_alnum(&tooltip);
        Win11RegRecord {
            subkey: subkey.to_owned(),
            tooltip,
            tooltip_alnum,
            exe_path: Some(exe_path.to_owned()),
            exe_exists,
            exe_stem,
            parent_name,
            has_snapshot,
            promoted,
        }
    }

    #[test]
    fn win11_matching_handles_store_apps_spaces_and_prefers_live_entries() {
        let reg = vec![
            record(
                "old_wa",
                "",
                r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2585_x64\WhatsApp.Root.exe",
                false,
                true,
                false,
            ),
            record(
                "new_wa",
                "",
                r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2647_x64\WhatsApp.Root.exe",
                true,
                true,
                false,
            ),
            record(
                "stream_deck",
                "",
                r"C:\Program Files\Elgato\StreamDeck\StreamDeck.exe",
                true,
                true,
                false,
            ),
            record(
                "obs",
                "",
                r"C:\Program Files\obs-studio\bin\64bit\obs64.exe",
                true,
                true,
                false,
            ),
        ];
        let mut cache = None;
        let wa = match_win11_record(&reg, "WhatsApp", &mut cache);
        assert_eq!(wa.map(|r| r.subkey.as_str()), Some("new_wa"));

        let sd = match_win11_record(&reg, "Stream Deck", &mut cache);
        assert_eq!(sd.map(|r| r.subkey.as_str()), Some("stream_deck"));

        let obs = match_win11_record(&reg, "OBS Studio", &mut cache);
        assert_eq!(obs.map(|r| r.subkey.as_str()), Some("obs"));
    }

    #[test]
    fn isolate_live_tile_icon_removes_exterior_bg_and_preserves_interior() {
        // 20x20 tile with dark-gray flyout background [32, 32, 32, 255] and
        // a 10x10 bright green ring [0, 220, 0, 255] enclosing a dark-gray hole.
        let (w, h) = (20u32, 20u32);
        let mut tile = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                let in_outer = (5..15).contains(&x) && (5..15).contains(&y);
                let in_inner = (8..12).contains(&x) && (8..12).contains(&y);
                if in_outer && !in_inner {
                    tile[o..o + 4].copy_from_slice(&[0, 220, 0, 255]);
                } else {
                    tile[o..o + 4].copy_from_slice(&[32, 32, 32, 255]);
                }
            }
        }
        let Some(icon) = isolate_live_tile_icon(w, h, tile) else {
            panic!("should isolate 10x10 icon");
        };
        assert_eq!((icon.width, icon.height), (10, 10));
        // Interior center pixel (5, 5) must stay opaque even though it matches bg color.
        let center = ((5 * icon.width + 5) * 4) as usize;
        assert_eq!(icon.bgra[center + 3], 255);
    }
}
