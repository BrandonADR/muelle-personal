//! Read-only reader for Windows' live toast notifications from
//! `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db` using the
//! system-provided `winsqlite3.dll` (no extra Rust dependencies required).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, PoisonError,
    mpsc::{self, RecvTimeoutError},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{CloseHandle, FreeLibrary, HWND, LPARAM, WPARAM},
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        },
        UI::{
            Shell::{
                AO_NONE, ApplicationActivationManager, IApplicationActivationManager,
                KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
            },
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GetWindowTextW,
                GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW, SW_RESTORE,
                SW_SHOWNORMAL, SetForegroundWindow, ShowWindow,
            },
        },
    },
    core::{BOOL, GUID, HSTRING, PCSTR, PCWSTR, PWSTR, w},
};

/// A Windows toast notification ready for display in the Notification Center.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastNotification {
    pub id: i64,
    /// Raw Windows `NotificationHandler.PrimaryId` (AUMID or executable path).
    pub app_id: String,
    pub app_name: String,
    pub title: String,
    pub body: String,
    /// Optional safe URI (`https://`, `ms-settings:`, etc.) from the toast payload.
    pub launch_uri: Option<String>,
    /// Unix timestamp in seconds (UTC), converted from Windows FILETIME.
    pub arrival_unix_secs: i64,
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;
const SQLITE_OPEN_URI: c_int = 0x0000_0040;

type OpenV2Fn =
    unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type CloseV2Fn = unsafe extern "C" fn(*mut c_void) -> c_int;
type PrepareV2Fn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type StepFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type FinalizeFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type ColumnInt64Fn = unsafe extern "C" fn(*mut c_void, c_int) -> i64;
type ColumnTextFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const u8;
type ColumnBlobFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const u8;
type ColumnBytesFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type BusyTimeoutFn = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

struct WinSqlite {
    module: windows::Win32::Foundation::HMODULE,
    open_v2: OpenV2Fn,
    close_v2: CloseV2Fn,
    prepare_v2: PrepareV2Fn,
    step: StepFn,
    finalize: FinalizeFn,
    column_int64: ColumnInt64Fn,
    column_text: ColumnTextFn,
    column_blob: ColumnBlobFn,
    column_bytes: ColumnBytesFn,
    busy_timeout: BusyTimeoutFn,
}

impl WinSqlite {
    fn load() -> Option<Self> {
        // SAFETY: `winsqlite3.dll` ships in System32 on Windows 10/11.
        unsafe {
            let module = LoadLibraryW(w!("winsqlite3.dll")).ok()?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let Some(ptr) = GetProcAddress(module, PCSTR(concat!($name, "\0").as_ptr()))
                    else {
                        let _ = FreeLibrary(module);
                        return None;
                    };
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(ptr)
                }};
            }
            Some(Self {
                module,
                open_v2: sym!("sqlite3_open_v2", OpenV2Fn),
                close_v2: sym!("sqlite3_close_v2", CloseV2Fn),
                prepare_v2: sym!("sqlite3_prepare_v2", PrepareV2Fn),
                step: sym!("sqlite3_step", StepFn),
                finalize: sym!("sqlite3_finalize", FinalizeFn),
                column_int64: sym!("sqlite3_column_int64", ColumnInt64Fn),
                column_text: sym!("sqlite3_column_text", ColumnTextFn),
                column_blob: sym!("sqlite3_column_blob", ColumnBlobFn),
                column_bytes: sym!("sqlite3_column_bytes", ColumnBytesFn),
                busy_timeout: sym!("sqlite3_busy_timeout", BusyTimeoutFn),
            })
        }
    }
}

impl Drop for WinSqlite {
    fn drop(&mut self) {
        // SAFETY: Frees the handle loaded in `WinSqlite::load`.
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

fn db_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let path = PathBuf::from(base)
        .join("Microsoft")
        .join("Windows")
        .join("Notifications")
        .join("wpndatabase.db");
    path.exists().then_some(path)
}

fn filetime_to_unix_secs(ft: i64) -> i64 {
    // Windows FILETIME epoch is 1601-01-01; Unix epoch is 1970-01-01 (11644473600s later).
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    if ft <= 0 {
        return 0;
    }
    (ft / 10_000_000).saturating_sub(EPOCH_DIFF_SECS)
}

fn decode_xml_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    if let Ok(code) = u32::from_str_radix(&entity[2..], 16)
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    }
                }
                _ if entity.starts_with('#') => {
                    if let Ok(code) = entity[1..].parse::<u32>()
                        && let Some(ch) = char::from_u32(code)
                    {
                        out.push(ch);
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Extracts `(title, body)` text lines from a Windows toast XML `<payload>`.
pub(crate) fn parse_toast_xml(xml: &str) -> (String, String) {
    let mut lines = Vec::new();
    let mut cursor = xml;
    while let Some(start) = cursor.find("<text") {
        cursor = &cursor[start + 5..];
        // Ensure `<text>` or `<text ...>` (not `<textfoo>`).
        if let Some(next) = cursor.as_bytes().first()
            && !matches!(next, b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')
        {
            continue;
        }
        let Some(gt) = cursor.find('>') else {
            break;
        };
        // Skip self-closing `<text .../>`.
        if gt > 0 && cursor.as_bytes()[gt - 1] == b'/' {
            cursor = &cursor[gt + 1..];
            continue;
        }
        cursor = &cursor[gt + 1..];
        let Some(end) = cursor.find("</text>") else {
            break;
        };
        let raw = decode_xml_entities(&cursor[..end]);
        let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
        cursor = &cursor[end + 7..];
    }
    let title = lines.first().cloned().unwrap_or_default();
    let body = if lines.len() > 1 {
        lines[1..].join(" — ")
    } else {
        String::new()
    };
    (title, body)
}

fn is_safe_uri(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "https://",
        "http://",
        "ms-settings:",
        "mailto:",
        "windowsdefender:",
        "outlookcal:",
        "ms-clock:",
        "ms-windows-store:",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let needle = name.as_bytes();
    let mut i = 0;
    while i + needle.len() + 2 < bytes.len() {
        if bytes[i..].starts_with(needle)
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && bytes[i + needle.len()] == b'='
        {
            let quote = bytes[i + needle.len() + 1];
            if quote == b'"' || quote == b'\'' {
                let start = i + needle.len() + 2;
                if let Some(rel_end) = bytes[start..].iter().position(|&b| b == quote) {
                    let raw = &tag[start..start + rel_end];
                    return Some(decode_xml_entities(raw).trim().to_owned());
                }
            }
        }
        i += 1;
    }
    None
}

/// Extracts a safe launch URI from `<toast launch="...">` when present.
pub(crate) fn parse_toast_launch_uri(xml: &str) -> Option<String> {
    let start = xml.find("<toast")?;
    let rest = &xml[start..];
    let gt = rest.find('>')?;
    let tag = &rest[..gt];
    let launch = xml_attr(tag, "launch")?;
    is_safe_uri(&launch).then_some(launch)
}

/// Turns a raw AppUserModelId (`PrimaryId`) into a clean display name when
/// `HandlerAssets` does not have an explicit `DisplayName`.
pub(crate) fn friendly_app_name(primary_id: &str) -> String {
    let trimmed = primary_id.trim();
    if trimmed.is_empty() {
        return "Windows".to_owned();
    }
    // Strip trailing `!App` / `!AppId` and package publisher hash `_8wekyb3d8bbwe`.
    let before_bang = trimmed.split('!').next().unwrap_or(trimmed);
    let before_hash = before_bang.split('_').next().unwrap_or(before_bang);
    // Strip path if it's an exe path like `{GUID}\App\foo.exe`.
    let tail = before_hash
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(before_hash);
    let no_ext = tail
        .strip_suffix(".exe")
        .or_else(|| tail.strip_suffix(".EXE"))
        .unwrap_or(tail);
    // Strip common vendor prefixes (`Microsoft.Windows.Foo` -> `Foo`).
    let short = no_ext
        .rsplit('.')
        .find(|seg| !seg.is_empty() && !seg.eq_ignore_ascii_case("App"))
        .unwrap_or(no_ext);
    if short.is_empty() {
        "Windows".to_owned()
    } else {
        short.to_owned()
    }
}

/// Reads the most recent Windows toast notifications (newest first, up to `limit`).
/// Safe to call from a background thread; returns an empty Vec if unavailable.
#[must_use]
pub fn list_recent(limit: usize) -> Vec<ToastNotification> {
    let Some(path) = db_path() else {
        return Vec::new();
    };
    let Some(sql) = WinSqlite::load() else {
        return Vec::new();
    };
    let uri = format!("file:{}?mode=ro", path.to_string_lossy().replace('\\', "/"));
    let Ok(c_uri) = CString::new(uri) else {
        return Vec::new();
    };

    let mut db: *mut c_void = std::ptr::null_mut();
    // SAFETY: Standard read-only SQLite open on Windows' notification DB.
    let rc = unsafe {
        (sql.open_v2)(
            c_uri.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
            std::ptr::null(),
        )
    };
    if rc != SQLITE_OK || db.is_null() {
        if !db.is_null() {
            unsafe {
                (sql.close_v2)(db);
            }
        }
        return Vec::new();
    }

    unsafe {
        (sql.busy_timeout)(db, 250);
    }

    let query = format!(
        "SELECT n.Id, \
                COALESCE((SELECT ha.AssetValue FROM HandlerAssets ha \
                          WHERE ha.HandlerId = n.HandlerId AND ha.AssetKey = 'DisplayName' LIMIT 1), \
                         h.PrimaryId, '') AS AppName, \
                n.Payload, \
                n.ArrivalTime, \
                COALESCE(h.PrimaryId, '') AS PrimaryId \
         FROM Notification n \
         LEFT JOIN NotificationHandler h ON h.RecordId = n.HandlerId \
         WHERE n.Type = 'toast' AND n.Payload IS NOT NULL \
         ORDER BY n.ArrivalTime DESC \
         LIMIT {}",
        limit.clamp(1, 50)
    );
    let Ok(c_query) = CString::new(query) else {
        unsafe {
            (sql.close_v2)(db);
        }
        return Vec::new();
    };

    let mut stmt: *mut c_void = std::ptr::null_mut();
    let prep =
        unsafe { (sql.prepare_v2)(db, c_query.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };

    let mut out = Vec::new();
    if prep == SQLITE_OK && !stmt.is_null() {
        loop {
            // SAFETY: Valid prepared statement.
            let step = unsafe { (sql.step)(stmt) };
            if step != SQLITE_ROW {
                break;
            }
            let id = unsafe { (sql.column_int64)(stmt, 0) };
            let raw_app = unsafe {
                let ptr = (sql.column_text)(stmt, 1);
                if ptr.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(ptr.cast::<c_char>())
                        .to_string_lossy()
                        .into_owned()
                }
            };
            let payload = unsafe {
                let ptr = (sql.column_blob)(stmt, 2);
                let len = (sql.column_bytes)(stmt, 2).max(0) as usize;
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr, len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            };
            let arrival_ft = unsafe { (sql.column_int64)(stmt, 3) };
            let app_id = unsafe {
                let ptr = (sql.column_text)(stmt, 4);
                if ptr.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(ptr.cast::<c_char>())
                        .to_string_lossy()
                        .trim()
                        .to_owned()
                }
            };
            let (title, body) = parse_toast_xml(&payload);
            if title.is_empty() && body.is_empty() {
                continue;
            }
            let launch_uri = parse_toast_launch_uri(&payload);
            let app_name =
                if raw_app.contains('!') || raw_app.contains('\\') || raw_app.contains('_') {
                    friendly_app_name(&raw_app)
                } else if raw_app.trim().is_empty() {
                    "Windows".to_owned()
                } else {
                    raw_app.trim().to_owned()
                };
            out.push(ToastNotification {
                id,
                app_id,
                app_name,
                title,
                body,
                launch_uri,
                arrival_unix_secs: filetime_to_unix_secs(arrival_ft),
            });
        }
        unsafe {
            (sql.finalize)(stmt);
        }
    }

    unsafe {
        (sql.close_v2)(db);
    }
    out
}

/// How often `Watch` checks `PRAGMA data_version` on Windows' notification DB.
const WATCH_CHECK_EVERY: Duration = Duration::from_secs(1);

enum WatchControl {
    Pause(bool),
    Stop,
}

/// Lightweight background watcher for Windows toast notifications in
/// `wpndatabase.db`. Polls only `PRAGMA data_version` once per second while
/// active and sleeps completely (`0` wakeups) while paused for a full-screen
/// game.
pub struct Watch {
    toasts: Arc<Mutex<Vec<(i64, i64)>>>,
    control: Option<mpsc::Sender<WatchControl>>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// Starts watching `wpndatabase.db` and posts `message` to `window`
    /// whenever the recent toast list changes. Returns `None` if unavailable.
    #[must_use]
    pub fn start(window: HWND, message: u32) -> Option<Self> {
        let path = db_path()?;
        let toasts = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&toasts);
        let (control, rx) = mpsc::channel();
        let (ready, opened) = mpsc::channel();
        let window = window.0 as isize;
        let thread = thread::Builder::new()
            .name("muelle-notifs".into())
            .spawn(move || {
                crate::power::set_thread_efficiency(true);
                let Some(sql) = WinSqlite::load() else {
                    let _ = ready.send(false);
                    return;
                };
                let uri = format!("file:{}?mode=ro", path.to_string_lossy().replace('\\', "/"));
                let Ok(c_uri) = CString::new(uri) else {
                    let _ = ready.send(false);
                    return;
                };
                let mut db: *mut c_void = std::ptr::null_mut();
                // SAFETY: Standard read-only SQLite open on Windows' notification DB.
                let rc = unsafe {
                    (sql.open_v2)(
                        c_uri.as_ptr(),
                        &mut db,
                        SQLITE_OPEN_READONLY | SQLITE_OPEN_URI,
                        std::ptr::null(),
                    )
                };
                if rc != SQLITE_OK || db.is_null() {
                    if !db.is_null() {
                        unsafe {
                            (sql.close_v2)(db);
                        }
                    }
                    let _ = ready.send(false);
                    return;
                }
                unsafe {
                    (sql.busy_timeout)(db, 250);
                }
                let _ = ready.send(true);
                let mut version = None;
                let mut initialized = false;
                let mut paused = false;
                loop {
                    if !paused {
                        let now = query_data_version(&sql, db);
                        if !initialized || (now.is_some() && now != version) {
                            initialized = true;
                            version = now;
                            let read = query_recent_toast_ids(&sql, db, 25);
                            let mut current = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            if *current != read {
                                *current = read;
                                drop(current);
                                // SAFETY: Posts a scalar notification to the owner window.
                                unsafe {
                                    let _ = PostMessageW(
                                        Some(HWND(window as *mut _)),
                                        message,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        }
                    }
                    let cmd = if paused {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    } else {
                        rx.recv_timeout(WATCH_CHECK_EVERY)
                    };
                    match cmd {
                        Ok(WatchControl::Pause(p)) => paused = p,
                        Err(RecvTimeoutError::Timeout) => {}
                        Ok(WatchControl::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                unsafe {
                    (sql.close_v2)(db);
                }
            })
            .ok()?;
        if !opened.recv().unwrap_or(false) {
            let _ = thread.join();
            return None;
        }
        Some(Self {
            toasts,
            control: Some(control),
            thread: Some(thread),
        })
    }

    /// Suspends or resumes background 1 Hz SQLite polling without closing the
    /// handle; resuming checks immediately for any toasts received meanwhile.
    pub fn set_paused(&self, paused: bool) {
        if let Some(control) = &self.control {
            let _ = control.send(WatchControl::Pause(paused));
        }
    }

    /// Returns the most recently observed toast `(id, arrival_unix_secs)` pairs.
    #[must_use]
    pub fn toasts(&self) -> Vec<(i64, i64)> {
        self.toasts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.send(WatchControl::Stop);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn query_data_version(sql: &WinSqlite, db: *mut c_void) -> Option<i64> {
    let query = CString::new("PRAGMA data_version").ok()?;
    let mut stmt: *mut c_void = std::ptr::null_mut();
    // SAFETY: Valid SQLite connection and null-terminated query string.
    let rc = unsafe { (sql.prepare_v2)(db, query.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
    if rc != SQLITE_OK || stmt.is_null() {
        return None;
    }
    unsafe {
        let step = (sql.step)(stmt);
        let value = (step == SQLITE_ROW).then(|| (sql.column_int64)(stmt, 0));
        (sql.finalize)(stmt);
        value
    }
}

fn query_recent_toast_ids(sql: &WinSqlite, db: *mut c_void, limit: usize) -> Vec<(i64, i64)> {
    let query = format!(
        "SELECT n.Id, n.Payload, n.ArrivalTime \
         FROM Notification n \
         WHERE n.Type = 'toast' AND n.Payload IS NOT NULL \
         ORDER BY n.ArrivalTime DESC \
         LIMIT {}",
        limit.clamp(1, 50)
    );
    let Ok(c_query) = CString::new(query) else {
        return Vec::new();
    };
    let mut stmt: *mut c_void = std::ptr::null_mut();
    // SAFETY: Valid SQLite connection and null-terminated query string.
    let prep =
        unsafe { (sql.prepare_v2)(db, c_query.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) };
    let mut out = Vec::new();
    if prep == SQLITE_OK && !stmt.is_null() {
        loop {
            let step = unsafe { (sql.step)(stmt) };
            if step != SQLITE_ROW {
                break;
            }
            let id = unsafe { (sql.column_int64)(stmt, 0) };
            let payload = unsafe {
                let ptr = (sql.column_blob)(stmt, 1);
                let len = (sql.column_bytes)(stmt, 1).max(0) as usize;
                if ptr.is_null() || len == 0 {
                    String::new()
                } else {
                    let bytes = std::slice::from_raw_parts(ptr, len);
                    String::from_utf8_lossy(bytes).into_owned()
                }
            };
            let arrival_ft = unsafe { (sql.column_int64)(stmt, 2) };
            let (title, body) = parse_toast_xml(&payload);
            if title.is_empty() && body.is_empty() {
                continue;
            }
            out.push((id, filetime_to_unix_secs(arrival_ft)));
        }
        unsafe {
            (sql.finalize)(stmt);
        }
    }
    out
}

fn shell_open(target: &str) -> bool {
    let wide = HSTRING::from(target);
    // SAFETY: Standard ShellExecuteW call for a URL, app path, or shell URI.
    let res = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    res.0 as isize > 32
}

fn expand_known_folder_path(raw: &str) -> Option<PathBuf> {
    if raw.starts_with('{') {
        let end = raw.find('}')?;
        let guid = GUID::try_from(&raw[1..end]).ok()?;
        // SAFETY: Known folder string is freed with CoTaskMemFree.
        let prefix = unsafe {
            let path = SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None).ok()?;
            let result = path.to_string().ok();
            CoTaskMemFree(Some(path.0.cast()));
            result?
        };
        Some(PathBuf::from(prefix).join(raw[end + 1..].trim_start_matches(['\\', '/'])))
    } else {
        Some(PathBuf::from(raw))
    }
}

fn process_image_path(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: Read-only PID query on a top-level window.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return None;
    }
    // SAFETY: Minimal query-only process open; closed immediately after reading path.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        let r = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        r
    };
    (ok && len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

fn bring_window_to_front(hwnd: HWND) -> bool {
    // SAFETY: Standard Win32 window restore and foreground activation.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

fn focus_window_by_exe(target_exe: &Path) -> bool {
    struct Search {
        exe_lower: String,
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-local `Search` struct.
        let state = unsafe { &mut *(lparam.0 as *mut Search) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        if let Some(path) = process_image_path(hwnd)
            && path.to_ascii_lowercase() == state.exe_lower
        {
            state.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut state = Search {
        exe_lower: target_exe.to_string_lossy().to_ascii_lowercase(),
        found: None,
    };
    // SAFETY: Enumerates top-level windows with stack-local state.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut state) as isize));
    }
    state.found.is_some_and(bring_window_to_front)
}

fn focus_window_by_name(app_name: &str) -> bool {
    let needle = app_name.trim().to_ascii_lowercase();
    if needle.is_empty() || needle == "windows" {
        return false;
    }
    struct Search {
        needle: String,
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the stack-local `Search` struct.
        let state = unsafe { &mut *(lparam.0 as *mut Search) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        if let Some(path) = process_image_path(hwnd) {
            let stem = Path::new(&path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !stem.is_empty() && (stem == state.needle || stem.contains(&state.needle)) {
                state.found = Some(hwnd);
                return BOOL(0);
            }
        }
        let mut title = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, &mut title) };
        if len > 0 {
            let text = String::from_utf16_lossy(&title[..len as usize]).to_ascii_lowercase();
            if text.contains(&state.needle) {
                state.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut state = Search {
        needle,
        found: None,
    };
    // SAFETY: Enumerates top-level windows with stack-local state.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut state) as isize));
    }
    state.found.is_some_and(bring_window_to_front)
}

fn system_toast_uri(app_id: &str) -> Option<&'static str> {
    let lower = app_id.to_ascii_lowercase();
    if !lower.contains("systemtoast") && !lower.contains("windows.defender") {
        return None;
    }
    if lower.contains("security") || lower.contains("defender") {
        Some("windowsdefender:")
    } else if lower.contains("update") {
        Some("ms-settings:windowsupdate")
    } else if lower.contains("bluetooth") || lower.contains("bth") {
        Some("ms-settings:bluetooth")
    } else if lower.contains("wifi") || lower.contains("network") {
        Some("ms-settings:network")
    } else if lower.contains("audio") || lower.contains("sound") {
        Some("ms-settings:sound")
    } else if lower.contains("display") {
        Some("ms-settings:display")
    } else if lower.contains("storage") {
        Some("ms-settings:storagesense")
    } else if lower.contains("power") || lower.contains("battery") {
        Some("ms-settings:powersleep")
    } else {
        Some("ms-settings:notifications")
    }
}

fn activate_aumid(app_id: &str) -> bool {
    // SAFETY: Short-lived COM STA initialization for IApplicationActivationManager.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
    let activated = unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        CoCreateInstance::<_, IApplicationActivationManager>(
            &ApplicationActivationManager,
            None,
            CLSCTX_LOCAL_SERVER,
        )
        .and_then(|mgr| {
            let wide = HSTRING::from(app_id);
            mgr.ActivateApplication(PCWSTR(wide.as_ptr()), PCWSTR::null(), AO_NONE)
        })
        .is_ok()
    };
    if com_ok {
        // SAFETY: Balances CoInitializeEx on this thread.
        unsafe {
            CoUninitialize();
        }
    }
    activated
}

/// Opens or focuses the application associated with a clicked notification.
/// Safe to call from a background worker thread.
pub fn open_notification(app_id: &str, app_name: &str, launch_uri: Option<&str>) -> bool {
    if let Some(uri) = launch_uri
        && is_safe_uri(uri)
        && shell_open(uri)
    {
        return true;
    }
    if let Some(uri) = system_toast_uri(app_id)
        && shell_open(uri)
    {
        return true;
    }
    let trimmed = app_id.trim();
    if !trimmed.is_empty() {
        let looks_like_path = trimmed.starts_with('{')
            || trimmed.contains('\\')
            || trimmed.contains('/')
            || trimmed.to_ascii_lowercase().ends_with(".exe");
        if looks_like_path && let Some(path) = expand_known_folder_path(trimmed) {
            if focus_window_by_exe(&path) {
                return true;
            }
            if path.exists() && shell_open(&path.to_string_lossy()) {
                return true;
            }
        }
        if activate_aumid(trimmed) {
            return true;
        }
        if shell_open(&format!("shell:AppsFolder\\{trimmed}")) {
            return true;
        }
    }
    focus_window_by_name(app_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_toast_xml_with_entities() {
        let xml = r#"<toast><visual><binding template="ToastGeneric"><text id="1">WhatsApp &amp; Mensajes</text><text id="2">Hola &lt;Brandon&gt;</text><text id="3">¿Todo bien?</text></binding></visual></toast>"#;
        let (title, body) = parse_toast_xml(xml);
        assert_eq!(title, "WhatsApp & Mensajes");
        assert_eq!(body, "Hola <Brandon> — ¿Todo bien?");
    }

    #[test]
    fn cleans_app_user_model_ids() {
        assert_eq!(
            friendly_app_name(
                "Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows"
            ),
            "OutlookForWindows"
        );
        assert_eq!(
            friendly_app_name(r"C:\Program Files\Discord\Discord.exe"),
            "Discord"
        );
        assert_eq!(friendly_app_name(""), "Windows");
    }

    #[test]
    fn extracts_safe_launch_uri_and_maps_system_toasts() {
        assert_eq!(
            parse_toast_launch_uri(
                r#"<toast launch="https://example.com/a&amp;b"><visual/></toast>"#
            ),
            Some("https://example.com/a&b".to_owned())
        );
        assert_eq!(
            parse_toast_launch_uri(
                r#"<toast launch="action=openChat&amp;id=42"><visual/></toast>"#
            ),
            None
        );
        assert_eq!(
            system_toast_uri("Windows.SystemToast.SecurityAndMaintenance"),
            Some("windowsdefender:")
        );
        assert_eq!(
            system_toast_uri("Windows.SystemToast.WindowsUpdate.Notification"),
            Some("ms-settings:windowsupdate")
        );
        assert_eq!(
            system_toast_uri("5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App"),
            None
        );
    }
}
