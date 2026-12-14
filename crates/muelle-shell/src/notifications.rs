//! Read-only reader for Windows' live toast notifications from
//! `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db` using the
//! system-provided `winsqlite3.dll` (no extra Rust dependencies required).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;

use windows::{
    Win32::{
        Foundation::FreeLibrary,
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    },
    core::{PCSTR, w},
};

/// A Windows toast notification ready for display in the Notification Center.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastNotification {
    pub id: i64,
    pub app_name: String,
    pub title: String,
    pub body: String,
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
                n.ArrivalTime \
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
            let (title, body) = parse_toast_xml(&payload);
            if title.is_empty() && body.is_empty() {
                continue;
            }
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
                app_name,
                title,
                body,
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
}
