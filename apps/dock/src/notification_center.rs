//! Unified macOS-style glass Notification Center + Interactive Monthly Calendar
//! anchored on the right beneath the menu bar.
//!
//! Displays both live Windows toast notifications (top) and an interactive
//! monthly calendar (bottom) simultaneously in a single floating glass panel.

use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDate, Timelike};
use muelle_shell::{
    notifications::{self, ToastNotification},
    radios,
};
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::{
            Input::KeyboardAndMouse::VK_ESCAPE,
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, HWND_TOPMOST,
                IDC_ARROW, LoadCursorW, PostMessageW, RegisterClassW, SWP_HIDEWINDOW,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor,
                SetForegroundWindow, SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_KEYDOWN,
                WM_LBUTTONDOWN, WM_MOUSEWHEEL, WM_SETCURSOR, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{Interface, PCWSTR, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    appearance::{self, Material},
    gfx::{Gfx, Ink},
    scene::Theme,
};

const WINDOW_CLASS: PCWSTR = w!("MuelleNotificationCenterWindow");
const NOTIFS_READY: u32 = WM_APP + 61;

// Logical dimensions (scaled by monitor DPI).
const PANEL_W: f32 = 356.0;
const PAD: f32 = 12.0;
const GAP: f32 = 10.0;
const CARD_R: f32 = 14.0;
const PANEL_R: f32 = 18.0;

const NOTIF_HEADER_H: f32 = 34.0;
const NOTIF_ITEM_H: f32 = 60.0;
const NOTIF_ITEM_GAP: f32 = 6.0;
const NOTIF_EMPTY_H: f32 = 54.0;
const MAX_VISIBLE_NOTIFS: usize = 4;

const CAL_TOP_H: f32 = 44.0;
const CAL_NAV_H: f32 = 30.0;
const CAL_WEEK_H: f32 = 22.0;
const CAL_CELL_H: f32 = 30.0;
const CAL_FOOTER_H: f32 = 28.0;

#[derive(Clone, Copy, Debug)]
struct HitRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl HitRect {
    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalendarView {
    Days,
    Months,
    Years,
}

#[derive(Clone, Debug)]
enum Action {
    ClearAllNotifs,
    OpenNotif {
        id: i64,
        app_id: String,
        app_name: String,
        launch_uri: Option<String>,
    },
    DismissNotif(i64),
    OpenNotifSettings,
    PrevPage,
    NextPage,
    ZoomOutCalendar,
    GoToday,
    SelectDate(NaiveDate),
    SelectMonth(u32),
    SelectYear(i32),
    OpenCalendarApp,
}

struct Palette {
    card_fill: Color,
    card_border: Color,
    sub_card_fill: Color,
    pill_off: Color,
    row_active: Color,
    ink: Ink,
    accent_blue: Color,
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

fn palette(look: appearance::Look) -> Palette {
    if !look.glass.is_translucent() {
        return if look.light {
            Palette {
                card_fill: rgba(246, 246, 250, 255),
                card_border: rgba(0, 0, 0, 26),
                sub_card_fill: rgba(255, 255, 255, 255),
                pill_off: rgba(0, 0, 0, 20),
                row_active: rgba(0, 122, 255, 30),
                ink: Ink::Dark,
                accent_blue: rgba(0, 122, 255, 245),
            }
        } else {
            Palette {
                card_fill: rgba(54, 56, 62, 255),
                card_border: rgba(255, 255, 255, 26),
                sub_card_fill: rgba(64, 66, 74, 255),
                pill_off: rgba(255, 255, 255, 32),
                row_active: rgba(10, 132, 255, 56),
                ink: Ink::Light,
                accent_blue: rgba(10, 132, 255, 245),
            }
        };
    }
    if look.light {
        let (card_a, border_a, sub_a) = match look.material {
            Material::LiquidGlass => (92, 178, 120),
            Material::Frosted => (188, 126, 210),
            _ => (156, 118, 180),
        };
        Palette {
            card_fill: rgba(255, 255, 255, card_a),
            card_border: rgba(255, 255, 255, border_a),
            sub_card_fill: rgba(255, 255, 255, sub_a),
            pill_off: rgba(0, 0, 0, 22),
            row_active: rgba(0, 122, 255, 30),
            ink: Ink::Dark,
            accent_blue: rgba(0, 122, 255, 245),
        }
    } else {
        let (card_a, border_a, sub_a) = match look.material {
            Material::Clear => (14, 62, 20),
            Material::LiquidGlass => (20, 66, 26),
            Material::Frosted => (34, 36, 44),
            Material::Standard => (26, 30, 34),
        };
        Palette {
            card_fill: rgba(255, 255, 255, card_a),
            card_border: rgba(255, 255, 255, border_a),
            sub_card_fill: rgba(255, 255, 255, sub_a),
            pill_off: rgba(255, 255, 255, 32),
            row_active: rgba(10, 132, 255, 56),
            ink: Ink::Light,
            accent_blue: rgba(10, 132, 255, 245),
        }
    }
}

fn month_name_es(month: u32) -> &'static str {
    match month {
        1 => "Enero",
        2 => "Febrero",
        3 => "Marzo",
        4 => "Abril",
        5 => "Mayo",
        6 => "Junio",
        7 => "Julio",
        8 => "Agosto",
        9 => "Septiembre",
        10 => "Octubre",
        11 => "Noviembre",
        _ => "Diciembre",
    }
}

fn month_short_es(month: u32) -> &'static str {
    match month {
        1 => "Ene",
        2 => "Feb",
        3 => "Mar",
        4 => "Abr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Ago",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dic",
    }
}

/// Builds the 12-year decade picker grid `(decade_start - 1)..=(decade_start + 10)`,
/// matching the native Windows 11 calendar year selector.
fn decade_years(year: i32) -> (i32, [i32; 12]) {
    let start = year.div_euclid(10) * 10;
    (start, std::array::from_fn(|i| start - 1 + i as i32))
}

fn weekday_name_es(date: NaiveDate) -> &'static str {
    match date.weekday() {
        chrono::Weekday::Mon => "Lunes",
        chrono::Weekday::Tue => "Martes",
        chrono::Weekday::Wed => "Miércoles",
        chrono::Weekday::Thu => "Jueves",
        chrono::Weekday::Fri => "Viernes",
        chrono::Weekday::Sat => "Sábado",
        chrono::Weekday::Sun => "Domingo",
    }
}

fn format_relative_time(arrival_unix_secs: i64, now_unix_secs: i64) -> String {
    if arrival_unix_secs <= 0 {
        return String::new();
    }
    let diff = now_unix_secs.saturating_sub(arrival_unix_secs);
    if diff < 60 {
        "Ahora".to_owned()
    } else if diff < 3600 {
        format!("{} min", diff / 60)
    } else if diff < 86_400 {
        format!("{} h", diff / 3600)
    } else if diff < 172_800 {
        "Ayer".to_owned()
    } else {
        format!("{} d", diff / 86_400)
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = NaiveDate::from_ymd_opt(ny, nm, 1).unwrap_or_default();
    let curr = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_default();
    next.signed_duration_since(curr).num_days().max(28) as u32
}

/// Builds the 42-day (6×7, Monday-first) calendar grid for `(year, month)`.
fn calendar_grid(year: i32, month: u32) -> [NaiveDate; 42] {
    let first =
        NaiveDate::from_ymd_opt(year, month, 1).unwrap_or_else(|| Local::now().date_naive());
    let lead = first.weekday().num_days_from_monday() as i64;
    let start = first - chrono::Duration::days(lead);
    std::array::from_fn(|i| start + chrono::Duration::days(i as i64))
}

#[expect(
    clippy::too_many_arguments,
    reason = "DirectComposition rounded rectangle helper takes geometry and brush parameters"
)]
fn add_rounded_rect(
    gfx: &Gfx,
    layers: &VisualCollection,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    fill: Color,
    border: Option<Color>,
) -> Result<()> {
    let c = &gfx.compositor;
    let geometry = c.CreateRoundedRectangleGeometry()?;
    let inset = if border.is_some() { 0.5 } else { 0.0 };
    geometry.SetOffset(Vector2 { X: inset, Y: inset })?;
    geometry.SetSize(Vector2 {
        X: (width - inset * 2.0).max(0.0),
        Y: (height - inset * 2.0).max(0.0),
    })?;
    geometry.SetCornerRadius(Vector2 {
        X: radius.min(width / 2.0),
        Y: radius.min(height / 2.0),
    })?;
    let shape = c.CreateSpriteShapeWithGeometry(&geometry)?;
    shape.SetFillBrush(&c.CreateColorBrushWithColor(fill)?)?;
    if let Some(stroke) = border {
        shape.SetStrokeBrush(&c.CreateColorBrushWithColor(stroke)?)?;
        shape.SetStrokeThickness(1.0)?;
    }
    let visual = c.CreateShapeVisual()?;
    visual.SetSize(Vector2 {
        X: width,
        Y: height,
    })?;
    visual.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    visual.Shapes()?.Append(&shape)?;
    layers.InsertAtTop(&visual)?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "DirectComposition glyph helper takes position, scale, ink and opacity"
)]
fn add_glyph(
    gfx: &Gfx,
    layers: &VisualCollection,
    glyph: char,
    x: f32,
    y: f32,
    scale: f32,
    ink: Ink,
    opacity: f32,
) -> Result<()> {
    let brush = gfx.glyph_brush(&[(glyph, opacity)], scale, ink)?;
    let vis = gfx.compositor.CreateSpriteVisual()?;
    vis.SetSize(Vector2 {
        X: brush.width,
        Y: brush.height,
    })?;
    vis.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    let b: CompositionBrush = brush.brush.cast()?;
    vis.SetBrush(&b)?;
    layers.InsertAtTop(&vis)?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Text drawing helper needs layout bounds, size and color"
)]
fn add_text(
    gfx: &Gfx,
    layers: &VisualCollection,
    text: &str,
    x: f32,
    y: f32,
    max_width: f32,
    scale: f32,
    size: f32,
    bold: bool,
    ink: Ink,
    opacity: f32,
) -> Result<()> {
    let label = gfx.text_brush_fitted(text, scale, size, bold, ink, max_width)?;
    let vis = gfx.compositor.CreateSpriteVisual()?;
    vis.SetSize(Vector2 {
        X: label.width,
        Y: label.height,
    })?;
    vis.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    let b: CompositionBrush = label.brush.cast()?;
    vis.SetBrush(&b)?;
    vis.SetOpacity(opacity)?;
    layers.InsertAtTop(&vis)?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Centered text drawing helper needs cell rect, size and color"
)]
fn add_text_centered(
    gfx: &Gfx,
    layers: &VisualCollection,
    text: &str,
    cx: f32,
    cy: f32,
    cw: f32,
    ch: f32,
    scale: f32,
    size: f32,
    bold: bool,
    ink: Ink,
    opacity: f32,
) -> Result<()> {
    let label = gfx.text_brush_fitted(text, scale, size, bold, ink, cw)?;
    let vis = gfx.compositor.CreateSpriteVisual()?;
    vis.SetSize(Vector2 {
        X: label.width,
        Y: label.height,
    })?;
    vis.SetOffset(Vector3 {
        X: (cx + (cw - label.width) / 2.0).round(),
        Y: (cy + (ch - label.height) / 2.0).round(),
        Z: 0.0,
    })?;
    let b: CompositionBrush = label.brush.cast()?;
    vis.SetBrush(&b)?;
    vis.SetOpacity(opacity)?;
    layers.InsertAtTop(&vis)?;
    Ok(())
}

unsafe extern "system" fn nc_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let at = || ((l.0 & 0xFFFF) as i16 as f32, (l.0 >> 16) as i16 as f32);
    match msg {
        WM_SETCURSOR => {
            // SAFETY: Sets the standard arrow cursor over the panel.
            unsafe {
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cursor));
                }
            }
            return LRESULT(1);
        }
        WM_ACTIVATE => {
            if (w.0 & 0xFFFF) as u32 == WA_INACTIVE {
                crate::app::notification_center_dismiss();
            }
            return LRESULT(0);
        }
        WM_KEYDOWN if w.0 as u16 == VK_ESCAPE.0 => {
            crate::app::notification_center_dismiss();
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = at();
            crate::app::notification_center_press(x, y);
            return LRESULT(0);
        }
        WM_MOUSEWHEEL => {
            let delta = ((w.0 >> 16) as u16) as i16;
            crate::app::notification_center_scroll(delta);
            return LRESULT(0);
        }
        NOTIFS_READY => {
            crate::app::notification_center_refresh_async();
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: Standard Win32 default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: Registers the Notification Center popup window class once.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(nc_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PersistedState {
    #[serde(default)]
    cleared_before_unix: i64,
    #[serde(default)]
    dismissed: Vec<i64>,
}

fn state_path() -> std::path::PathBuf {
    muelle_config::default_path().with_file_name("notifications-state.json")
}

pub(crate) fn load_persisted_state() -> (i64, HashSet<i64>) {
    let Ok(text) = std::fs::read_to_string(state_path()) else {
        return (0, HashSet::new());
    };
    let Ok(state) = serde_json::from_str::<PersistedState>(&text) else {
        return (0, HashSet::new());
    };
    (
        state.cleared_before_unix,
        state.dismissed.into_iter().collect(),
    )
}

/// Returns whether any recent Windows toast notification is still unread/visible
/// given the persisted cleared timestamp and dismissed IDs.
#[must_use]
pub(crate) fn has_unread_toasts(
    toasts: &[(i64, i64)],
    cleared_before_unix: i64,
    dismissed: &HashSet<i64>,
) -> bool {
    toasts
        .iter()
        .any(|&(id, arrival)| !dismissed.contains(&id) && arrival > cleared_before_unix)
}

fn save_persisted_state(cleared_before_unix: i64, dismissed: &HashSet<i64>) {
    let mut ids: Vec<i64> = dismissed.iter().copied().collect();
    ids.sort_unstable();
    if ids.len() > 200 {
        ids.drain(..ids.len() - 200);
    }
    let state = PersistedState {
        cleared_before_unix,
        dismissed: ids,
    };
    if let Ok(json) = serde_json::to_string(&state) {
        let path = state_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, json);
    }
}

/// Interactive macOS-style Notification Center + Calendar panel owned by `App`.
pub struct NotificationCenter {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    visible: bool,
    closed_at: Option<Instant>,
    monitor: RECT,
    scale: f32,
    notifs: Vec<ToastNotification>,
    dismissed: HashSet<i64>,
    cleared_before_unix: i64,
    scroll: usize,
    view_year: i32,
    view_month: u32,
    selected_date: NaiveDate,
    cal_view: CalendarView,
    cal_top_px: f32,
    hits: Vec<(HitRect, Action)>,
    tx: Sender<Vec<ToastNotification>>,
    rx: Receiver<Vec<ToastNotification>>,
}

impl NotificationCenter {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Creates an interactive topmost popup window with DirectComposition.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle Notification Center"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?
        };
        // Enable DWM host backdrop opt-in BEFORE creating DesktopWindowTarget
        // so CreateHostBackdropBrush blurs the desktop instead of rendering black.
        let _ = muelle_shell::system::enable_host_backdrop(hwnd.0 as isize);
        let interop: ICompositorDesktopInterop = gfx.compositor.cast()?;
        // SAFETY: `hwnd` is alive and owned by `Self`.
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = gfx.compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        let (tx, rx) = mpsc::channel();
        let today = Local::now().date_naive();
        let (cleared_before_unix, dismissed) = load_persisted_state();
        Ok(Self {
            hwnd,
            _target: target,
            root,
            visible: false,
            closed_at: None,
            monitor: RECT::default(),
            scale: 1.0,
            notifs: Vec::new(),
            dismissed,
            cleared_before_unix,
            scroll: 0,
            view_year: today.year(),
            view_month: today.month(),
            selected_date: today,
            cal_view: CalendarView::Days,
            cal_top_px: 0.0,
            hits: Vec::new(),
            tx,
            rx,
        })
    }

    pub fn toggle(&mut self, gfx: &Gfx, monitor: RECT, scale: f32) -> Result<()> {
        if self.visible {
            self.hide();
            return Ok(());
        }
        if self
            .closed_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(220))
        {
            return Ok(());
        }
        let today = Local::now().date_naive();
        self.monitor = monitor;
        self.scale = scale;
        self.view_year = today.year();
        self.view_month = today.month();
        self.selected_date = today;
        self.cal_view = CalendarView::Days;
        self.scroll = 0;
        self.spawn_read_notifications();
        self.render(gfx)?;
        self.show_window();
        Ok(())
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn hide(&mut self) {
        // SAFETY: Hides our own popup window.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
        if self.visible {
            self.visible = false;
            self.closed_at = Some(Instant::now());
        }
    }

    fn spawn_read_notifications(&self) {
        let hwnd_raw = self.hwnd.0 as isize;
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("muelle-nc-read".into())
            .spawn(move || {
                let items = notifications::list_recent(25);
                let _ = tx.send(items);
                // SAFETY: Notifies our own Notification Center window.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd_raw as *mut _)),
                        NOTIFS_READY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            });
    }

    pub fn apply_async_notifications(&mut self, gfx: &Gfx) -> Result<()> {
        let mut latest = None;
        while let Ok(batch) = self.rx.try_recv() {
            latest = Some(batch);
        }
        if let Some(batch) = latest {
            self.notifs = batch;
            let visible_count = self.visible_notifs().len();
            let max_scroll = visible_count.saturating_sub(MAX_VISIBLE_NOTIFS);
            self.scroll = self.scroll.min(max_scroll);
            if self.visible {
                self.resize_if_visible();
                self.render(gfx)?;
            }
        }
        Ok(())
    }

    fn visible_notifs(&self) -> Vec<&ToastNotification> {
        self.notifs
            .iter()
            .filter(|n| {
                !self.dismissed.contains(&n.id) && n.arrival_unix_secs > self.cleared_before_unix
            })
            .collect()
    }

    pub fn has_visible_notifications(&self) -> bool {
        !self.visible_notifs().is_empty()
    }

    pub fn filter_state(&self) -> (i64, &HashSet<i64>) {
        (self.cleared_before_unix, &self.dismissed)
    }

    pub fn refresh_if_visible(&self) {
        if self.visible {
            self.spawn_read_notifications();
        }
    }

    fn notif_card_height(&self) -> f32 {
        let count = self.visible_notifs().len();
        if count == 0 {
            NOTIF_HEADER_H + NOTIF_EMPTY_H + 10.0
        } else {
            let shown = count.min(MAX_VISIBLE_NOTIFS) as f32;
            let scroll_hint = if count > MAX_VISIBLE_NOTIFS {
                18.0
            } else {
                0.0
            };
            NOTIF_HEADER_H
                + shown * NOTIF_ITEM_H
                + (shown - 1.0).max(0.0) * NOTIF_ITEM_GAP
                + scroll_hint
                + 12.0
        }
    }

    fn calendar_card_height() -> f32 {
        CAL_TOP_H + CAL_NAV_H + CAL_WEEK_H + 6.0 * CAL_CELL_H + CAL_FOOTER_H + 14.0
    }

    fn panel_height(&self) -> f32 {
        PAD * 2.0 + self.notif_card_height() + GAP + Self::calendar_card_height()
    }

    fn show_window(&mut self) {
        let s = self.scale;
        let w = (PANEL_W * s).round() as i32;
        let h = (self.panel_height() * s).round() as i32;
        let x = (self.monitor.right - w - (10.0 * s).round() as i32).max(self.monitor.left + 8);
        let y = self.monitor.top + (34.0 * s).round() as i32;
        // SAFETY: Positions and shows the popup window cleanly on top.
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.visible = true;
    }

    fn resize_if_visible(&self) {
        if !self.visible {
            return;
        }
        let s = self.scale;
        let w = (PANEL_W * s).round() as i32;
        let h = (self.panel_height() * s).round() as i32;
        let x = (self.monitor.right - w - (10.0 * s).round() as i32).max(self.monitor.left + 8);
        let y = self.monitor.top + (34.0 * s).round() as i32;
        // SAFETY: Resizes our own popup when notification count changes.
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
    }

    pub fn render(&mut self, gfx: &Gfx) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let width = px(PANEL_W);
        let height = px(self.panel_height());
        let radius = px(PANEL_R);
        // Always follow the Dock's selected design (Liquid Glass, Clear, Frosted, Light, Dark, Auto).
        let look = appearance::current();
        let pal = palette(look);

        self.hits.clear();
        self.root.SetSize(Vector2 {
            X: width,
            Y: height,
        })?;
        let layers = self.root.Children()?;
        layers.RemoveAll()?;

        let panel = Theme::floating_panel(
            look,
            gfx,
            Vector2 {
                X: width,
                Y: height,
            },
            radius,
            s,
        )?;
        layers.InsertAtTop(&panel)?;

        let inner_w = PANEL_W - PAD * 2.0;
        let mut cur_y = PAD;

        // ============================================================
        // SECTION 1: NOTIFICATIONS CARD
        // ============================================================
        let notif_h = self.notif_card_height();
        add_rounded_rect(
            gfx,
            &layers,
            px(PAD),
            px(cur_y),
            px(inner_w),
            px(notif_h),
            px(CARD_R),
            pal.card_fill,
            Some(pal.card_border),
        )?;

        let visible_list: Vec<ToastNotification> =
            self.visible_notifs().into_iter().cloned().collect();
        let total = visible_list.len();

        add_glyph(
            gfx,
            &layers,
            '\u{EA8F}',
            px(PAD + 12.0),
            px(cur_y + 10.0),
            s * 0.82,
            pal.ink,
            0.88,
        )?;
        add_text(
            gfx,
            &layers,
            "Notificaciones",
            px(PAD + 32.0),
            px(cur_y + 9.0),
            px(130.0),
            s,
            12.0,
            true,
            pal.ink,
            0.94,
        )?;

        if total > 0 {
            let badge_x = PAD + 132.0;
            let badge_y = cur_y + 8.5;
            add_rounded_rect(
                gfx,
                &layers,
                px(badge_x),
                px(badge_y),
                px(22.0),
                px(18.0),
                px(9.0),
                pal.accent_blue,
                None,
            )?;
            add_text_centered(
                gfx,
                &layers,
                &total.to_string(),
                px(badge_x),
                px(badge_y),
                px(22.0),
                px(18.0),
                s,
                10.0,
                true,
                Ink::Light,
                0.98,
            )?;

            // "Limpiar" pill button.
            let clr_w = 56.0;
            let clr_x = PAD + inner_w - clr_w - 36.0;
            let clr_y = cur_y + 7.0;
            add_rounded_rect(
                gfx,
                &layers,
                px(clr_x),
                px(clr_y),
                px(clr_w),
                px(20.0),
                px(7.0),
                pal.pill_off,
                None,
            )?;
            add_text_centered(
                gfx,
                &layers,
                "Limpiar",
                px(clr_x),
                px(clr_y),
                px(clr_w),
                px(20.0),
                s,
                10.0,
                false,
                pal.ink,
                0.88,
            )?;
            self.hits.push((
                HitRect {
                    x: px(clr_x),
                    y: px(clr_y),
                    w: px(clr_w),
                    h: px(20.0),
                },
                Action::ClearAllNotifs,
            ));
        }

        // Settings gear icon button.
        let gear_x = PAD + inner_w - 28.0;
        let gear_y = cur_y + 7.0;
        add_rounded_rect(
            gfx,
            &layers,
            px(gear_x),
            px(gear_y),
            px(20.0),
            px(20.0),
            px(7.0),
            pal.pill_off,
            None,
        )?;
        add_glyph(
            gfx,
            &layers,
            '\u{E713}',
            px(gear_x + 3.5),
            px(gear_y + 3.5),
            s * 0.72,
            pal.ink,
            0.82,
        )?;
        self.hits.push((
            HitRect {
                x: px(gear_x),
                y: px(gear_y),
                w: px(20.0),
                h: px(20.0),
            },
            Action::OpenNotifSettings,
        ));

        let list_y = cur_y + NOTIF_HEADER_H + 2.0;
        if visible_list.is_empty() {
            add_text_centered(
                gfx,
                &layers,
                "Sin notificaciones nuevas",
                px(PAD + 12.0),
                px(list_y),
                px(inner_w - 24.0),
                px(NOTIF_EMPTY_H),
                s,
                11.5,
                false,
                pal.ink,
                0.58,
            )?;
        } else {
            let now_unix = Local::now().timestamp();
            let start = self.scroll.min(total.saturating_sub(1));
            let slice = &visible_list[start..(start + MAX_VISIBLE_NOTIFS).min(total)];
            for (idx, item) in slice.iter().enumerate() {
                let ny = list_y + idx as f32 * (NOTIF_ITEM_H + NOTIF_ITEM_GAP);
                let nx = PAD + 8.0;
                let nw = inner_w - 16.0;
                add_rounded_rect(
                    gfx,
                    &layers,
                    px(nx),
                    px(ny),
                    px(nw),
                    px(NOTIF_ITEM_H),
                    px(11.0),
                    pal.sub_card_fill,
                    Some(pal.card_border),
                )?;
                // Register card click BEFORE the close button so `×` takes priority on hit-test.
                self.hits.push((
                    HitRect {
                        x: px(nx),
                        y: px(ny),
                        w: px(nw),
                        h: px(NOTIF_ITEM_H),
                    },
                    Action::OpenNotif {
                        id: item.id,
                        app_id: item.app_id.clone(),
                        app_name: item.app_name.clone(),
                        launch_uri: item.launch_uri.clone(),
                    },
                ));
                // App name + relative time + close button.
                add_text(
                    gfx,
                    &layers,
                    &item.app_name,
                    px(nx + 10.0),
                    px(ny + 6.0),
                    px(nw - 92.0),
                    s,
                    10.0,
                    true,
                    pal.ink,
                    0.68,
                )?;
                let rel = format_relative_time(item.arrival_unix_secs, now_unix);
                if !rel.is_empty() {
                    add_text(
                        gfx,
                        &layers,
                        &rel,
                        px(nx + nw - 76.0),
                        px(ny + 6.0),
                        px(48.0),
                        s,
                        9.8,
                        false,
                        pal.ink,
                        0.55,
                    )?;
                }
                let close_x = nx + nw - 24.0;
                let close_y = ny + 5.0;
                add_glyph(
                    gfx,
                    &layers,
                    '\u{E711}',
                    px(close_x + 4.0),
                    px(close_y + 3.0),
                    s * 0.62,
                    pal.ink,
                    0.56,
                )?;
                self.hits.push((
                    HitRect {
                        x: px(close_x - 2.0),
                        y: px(close_y - 2.0),
                        w: px(22.0),
                        h: px(22.0),
                    },
                    Action::DismissNotif(item.id),
                ));

                // Title + Body.
                add_text(
                    gfx,
                    &layers,
                    &item.title,
                    px(nx + 10.0),
                    px(ny + 22.0),
                    px(nw - 20.0),
                    s,
                    11.5,
                    true,
                    pal.ink,
                    0.96,
                )?;
                if !item.body.is_empty() {
                    add_text(
                        gfx,
                        &layers,
                        &item.body,
                        px(nx + 10.0),
                        px(ny + 39.0),
                        px(nw - 20.0),
                        s,
                        10.5,
                        false,
                        pal.ink,
                        0.76,
                    )?;
                }
            }
            if total > MAX_VISIBLE_NOTIFS {
                let end = (start + slice.len()).min(total);
                let hint_y = list_y
                    + slice.len() as f32 * NOTIF_ITEM_H
                    + (slice.len().saturating_sub(1)) as f32 * NOTIF_ITEM_GAP
                    + 3.0;
                add_text_centered(
                    gfx,
                    &layers,
                    &format!("{}–{} de {} · Desplaza con la rueda", start + 1, end, total),
                    px(PAD + 10.0),
                    px(hint_y),
                    px(inner_w - 20.0),
                    px(15.0),
                    s,
                    9.8,
                    false,
                    pal.ink,
                    0.55,
                )?;
            }
        }
        cur_y += notif_h + GAP;

        // ============================================================
        // SECTION 2: INTERACTIVE MONTHLY CALENDAR CARD
        // ============================================================
        let cal_h = Self::calendar_card_height();
        self.cal_top_px = px(cur_y);
        add_rounded_rect(
            gfx,
            &layers,
            px(PAD),
            px(cur_y),
            px(inner_w),
            px(cal_h),
            px(CARD_R),
            pal.card_fill,
            Some(pal.card_border),
        )?;

        let now = Local::now();
        let today = now.date_naive();
        let headline = format!(
            "{}, {} de {}",
            weekday_name_es(today),
            today.day(),
            month_name_es(today.month()).to_lowercase()
        );
        add_text(
            gfx,
            &layers,
            &headline,
            px(PAD + 12.0),
            px(cur_y + 9.0),
            px(inner_w - 86.0),
            s,
            13.0,
            true,
            pal.ink,
            0.96,
        )?;
        let time_str = format!("{:02}:{:02}", now.hour(), now.minute());
        add_text(
            gfx,
            &layers,
            &time_str,
            px(PAD + 12.0),
            px(cur_y + 26.5),
            px(100.0),
            s,
            10.5,
            false,
            pal.ink,
            0.64,
        )?;

        // "Hoy" jump button on top-right.
        let hoy_w = 50.0;
        let hoy_x = PAD + inner_w - hoy_w - 10.0;
        let hoy_y = cur_y + 11.0;
        let on_today = self.cal_view == CalendarView::Days
            && self.view_year == today.year()
            && self.view_month == today.month()
            && self.selected_date == today;
        add_rounded_rect(
            gfx,
            &layers,
            px(hoy_x),
            px(hoy_y),
            px(hoy_w),
            px(22.0),
            px(8.0),
            if on_today {
                pal.pill_off
            } else {
                pal.accent_blue
            },
            None,
        )?;
        add_text_centered(
            gfx,
            &layers,
            "Hoy",
            px(hoy_x),
            px(hoy_y),
            px(hoy_w),
            px(22.0),
            s,
            10.5,
            true,
            if on_today { pal.ink } else { Ink::Light },
            if on_today { 0.8 } else { 0.98 },
        )?;
        self.hits.push((
            HitRect {
                x: px(hoy_x),
                y: px(hoy_y),
                w: px(hoy_w),
                h: px(22.0),
            },
            Action::GoToday,
        ));

        // Calendar navigation row (`‹` [Month Year / Year / Decade] `›`).
        let nav_y = cur_y + CAL_TOP_H + 2.0;
        let btn_s = 24.0;
        let prev_x = PAD + 10.0;
        let next_x = PAD + inner_w - btn_s - 10.0;

        add_rounded_rect(
            gfx,
            &layers,
            px(prev_x),
            px(nav_y + 2.0),
            px(btn_s),
            px(btn_s),
            px(8.0),
            pal.pill_off,
            None,
        )?;
        add_glyph(
            gfx,
            &layers,
            '\u{E76B}',
            px(prev_x + 6.0),
            px(nav_y + 7.5),
            s * 0.72,
            pal.ink,
            0.88,
        )?;
        self.hits.push((
            HitRect {
                x: px(prev_x),
                y: px(nav_y + 2.0),
                w: px(btn_s),
                h: px(btn_s),
            },
            Action::PrevPage,
        ));

        add_rounded_rect(
            gfx,
            &layers,
            px(next_x),
            px(nav_y + 2.0),
            px(btn_s),
            px(btn_s),
            px(8.0),
            pal.pill_off,
            None,
        )?;
        add_glyph(
            gfx,
            &layers,
            '\u{E76C}',
            px(next_x + 7.0),
            px(nav_y + 7.5),
            s * 0.72,
            pal.ink,
            0.88,
        )?;
        self.hits.push((
            HitRect {
                x: px(next_x),
                y: px(nav_y + 2.0),
                w: px(btn_s),
                h: px(btn_s),
            },
            Action::NextPage,
        ));

        // Clickable center title button: drills Days -> Months -> Years (Windows 11 style).
        let (decade_start, years_grid) = decade_years(self.view_year);
        let title_label = match self.cal_view {
            CalendarView::Days => format!(
                "{} {}  \u{25BE}",
                month_name_es(self.view_month),
                self.view_year
            ),
            CalendarView::Months => format!("{}  \u{25BE}", self.view_year),
            CalendarView::Years => format!("{decade_start} \u{2013} {}", decade_start + 9),
        };
        let title_x = prev_x + btn_s + 10.0;
        let title_w = inner_w - (btn_s + 20.0) * 2.0;
        add_rounded_rect(
            gfx,
            &layers,
            px(title_x),
            px(nav_y + 2.0),
            px(title_w),
            px(btn_s),
            px(8.0),
            pal.sub_card_fill,
            Some(pal.card_border),
        )?;
        add_text_centered(
            gfx,
            &layers,
            &title_label,
            px(title_x),
            px(nav_y + 2.0),
            px(title_w),
            px(btn_s),
            s,
            11.8,
            true,
            pal.ink,
            0.94,
        )?;
        self.hits.push((
            HitRect {
                x: px(title_x),
                y: px(nav_y + 2.0),
                w: px(title_w),
                h: px(btn_s),
            },
            Action::ZoomOutCalendar,
        ));

        let grid_x = PAD + 10.0;
        let grid_w = inner_w - 20.0;
        let body_y = nav_y + CAL_NAV_H + 2.0;
        let body_h = CAL_WEEK_H + 6.0 * CAL_CELL_H;

        match self.cal_view {
            CalendarView::Days => {
                // Weekday column headers (Monday–Sunday).
                let col_w = grid_w / 7.0;
                for (col, label) in ["L", "M", "X", "J", "V", "S", "D"].into_iter().enumerate() {
                    add_text_centered(
                        gfx,
                        &layers,
                        label,
                        px(grid_x + col as f32 * col_w),
                        px(body_y),
                        px(col_w),
                        px(CAL_WEEK_H),
                        s,
                        10.5,
                        true,
                        pal.ink,
                        if col >= 5 { 0.45 } else { 0.62 },
                    )?;
                }

                // 6×7 date cells.
                let cells_y = body_y + CAL_WEEK_H;
                let grid = calendar_grid(self.view_year, self.view_month);
                for (idx, date) in grid.into_iter().enumerate() {
                    let row = idx / 7;
                    let col = idx % 7;
                    let cx = grid_x + col as f32 * col_w;
                    let cy = cells_y + row as f32 * CAL_CELL_H;
                    let in_month = date.month() == self.view_month && date.year() == self.view_year;
                    let is_today = date == today;
                    let is_selected = date == self.selected_date;

                    let pill = 26.0;
                    let px_c = cx + (col_w - pill) / 2.0;
                    let py_c = cy + (CAL_CELL_H - pill) / 2.0;

                    if is_today {
                        add_rounded_rect(
                            gfx,
                            &layers,
                            px(px_c),
                            px(py_c),
                            px(pill),
                            px(pill),
                            px(pill / 2.0),
                            pal.accent_blue,
                            None,
                        )?;
                    } else if is_selected {
                        add_rounded_rect(
                            gfx,
                            &layers,
                            px(px_c),
                            px(py_c),
                            px(pill),
                            px(pill),
                            px(pill / 2.0),
                            pal.row_active,
                            Some(pal.accent_blue),
                        )?;
                    }

                    let text_ink = if is_today { Ink::Light } else { pal.ink };
                    let opacity = if is_today {
                        0.99
                    } else if is_selected {
                        0.96
                    } else if !in_month {
                        0.30
                    } else if col >= 5 {
                        0.66
                    } else {
                        0.92
                    };
                    add_text_centered(
                        gfx,
                        &layers,
                        &date.day().to_string(),
                        px(cx),
                        px(cy),
                        px(col_w),
                        px(CAL_CELL_H),
                        s,
                        11.5,
                        is_today || is_selected,
                        text_ink,
                        opacity,
                    )?;
                    self.hits.push((
                        HitRect {
                            x: px(cx),
                            y: px(cy),
                            w: px(col_w),
                            h: px(CAL_CELL_H),
                        },
                        Action::SelectDate(date),
                    ));
                }
            }
            CalendarView::Months => {
                // 4×3 fast month picker grid (Ene..Dic).
                let cols = 4.0;
                let rows = 3.0;
                let gap = 8.0;
                let top_pad = 10.0;
                let cell_w = (grid_w - gap * (cols - 1.0)) / cols;
                let cell_h = (body_h - top_pad * 2.0 - gap * (rows - 1.0)) / rows;
                for m in 1..=12u32 {
                    let idx = (m - 1) as usize;
                    let row = (idx / 4) as f32;
                    let col = (idx % 4) as f32;
                    let cx = grid_x + col * (cell_w + gap);
                    let cy = body_y + top_pad + row * (cell_h + gap);
                    let is_current = self.view_year == today.year() && m == today.month();
                    let is_viewed = m == self.view_month;
                    let (fill, border, ink, opacity) = if is_current {
                        (pal.accent_blue, None, Ink::Light, 0.99)
                    } else if is_viewed {
                        (pal.row_active, Some(pal.accent_blue), pal.ink, 0.96)
                    } else {
                        (pal.sub_card_fill, Some(pal.card_border), pal.ink, 0.88)
                    };
                    add_rounded_rect(
                        gfx,
                        &layers,
                        px(cx),
                        px(cy),
                        px(cell_w),
                        px(cell_h),
                        px(11.0),
                        fill,
                        border,
                    )?;
                    add_text_centered(
                        gfx,
                        &layers,
                        month_short_es(m),
                        px(cx),
                        px(cy),
                        px(cell_w),
                        px(cell_h),
                        s,
                        12.0,
                        is_current || is_viewed,
                        ink,
                        opacity,
                    )?;
                    self.hits.push((
                        HitRect {
                            x: px(cx),
                            y: px(cy),
                            w: px(cell_w),
                            h: px(cell_h),
                        },
                        Action::SelectMonth(m),
                    ));
                }
            }
            CalendarView::Years => {
                // 4×3 fast year/decade picker grid.
                let cols = 4.0;
                let rows = 3.0;
                let gap = 8.0;
                let top_pad = 10.0;
                let cell_w = (grid_w - gap * (cols - 1.0)) / cols;
                let cell_h = (body_h - top_pad * 2.0 - gap * (rows - 1.0)) / rows;
                for (idx, year) in years_grid.into_iter().enumerate() {
                    let row = (idx / 4) as f32;
                    let col = (idx % 4) as f32;
                    let cx = grid_x + col * (cell_w + gap);
                    let cy = body_y + top_pad + row * (cell_h + gap);
                    let in_decade = year >= decade_start && year < decade_start + 10;
                    let is_current = year == today.year();
                    let is_viewed = year == self.view_year;
                    let (fill, border, ink, opacity) = if is_current {
                        (pal.accent_blue, None, Ink::Light, 0.99)
                    } else if is_viewed {
                        (pal.row_active, Some(pal.accent_blue), pal.ink, 0.96)
                    } else if !in_decade {
                        (pal.sub_card_fill, Some(pal.card_border), pal.ink, 0.42)
                    } else {
                        (pal.sub_card_fill, Some(pal.card_border), pal.ink, 0.90)
                    };
                    add_rounded_rect(
                        gfx,
                        &layers,
                        px(cx),
                        px(cy),
                        px(cell_w),
                        px(cell_h),
                        px(11.0),
                        fill,
                        border,
                    )?;
                    add_text_centered(
                        gfx,
                        &layers,
                        &year.to_string(),
                        px(cx),
                        px(cy),
                        px(cell_w),
                        px(cell_h),
                        s,
                        12.0,
                        is_current || is_viewed,
                        ink,
                        opacity,
                    )?;
                    self.hits.push((
                        HitRect {
                            x: px(cx),
                            y: px(cy),
                            w: px(cell_w),
                            h: px(cell_h),
                        },
                        Action::SelectYear(year),
                    ));
                }
            }
        }

        // Footer bar showing selected date (with year) + shortcut to open Windows Calendar.
        let foot_y = body_y + body_h + 4.0;
        let sel_text = format!(
            "{} {} {} {}",
            weekday_name_es(self.selected_date),
            self.selected_date.day(),
            month_short_es(self.selected_date.month()).to_lowercase(),
            self.selected_date.year()
        );
        add_text(
            gfx,
            &layers,
            &sel_text,
            px(PAD + 12.0),
            px(foot_y + 5.0),
            px(inner_w - 118.0),
            s,
            10.5,
            false,
            pal.ink,
            0.68,
        )?;
        let open_w = 92.0;
        let open_x = PAD + inner_w - open_w - 10.0;
        add_rounded_rect(
            gfx,
            &layers,
            px(open_x),
            px(foot_y + 2.0),
            px(open_w),
            px(22.0),
            px(8.0),
            pal.pill_off,
            None,
        )?;
        add_text_centered(
            gfx,
            &layers,
            "Calendario…",
            px(open_x),
            px(foot_y + 2.0),
            px(open_w),
            px(22.0),
            s,
            10.5,
            false,
            pal.ink,
            0.88,
        )?;
        self.hits.push((
            HitRect {
                x: px(open_x),
                y: px(foot_y + 2.0),
                w: px(open_w),
                h: px(22.0),
            },
            Action::OpenCalendarApp,
        ));

        Ok(())
    }

    pub fn on_press(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        let clicked = self
            .hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, act)| act.clone());
        let Some(action) = clicked else {
            return Ok(());
        };
        match action {
            Action::ClearAllNotifs => {
                let now = Local::now().timestamp();
                let newest = self
                    .notifs
                    .iter()
                    .map(|n| n.arrival_unix_secs)
                    .max()
                    .unwrap_or(now);
                for n in &self.notifs {
                    self.dismissed.insert(n.id);
                }
                self.cleared_before_unix = self.cleared_before_unix.max(newest).max(now);
                save_persisted_state(self.cleared_before_unix, &self.dismissed);
                self.scroll = 0;
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::OpenNotif {
                id,
                app_id,
                app_name,
                launch_uri,
            } => {
                self.dismissed.insert(id);
                save_persisted_state(self.cleared_before_unix, &self.dismissed);
                let visible_count = self.visible_notifs().len();
                let max_scroll = visible_count.saturating_sub(MAX_VISIBLE_NOTIFS);
                self.scroll = self.scroll.min(max_scroll);
                self.hide();
                let _ = std::thread::Builder::new()
                    .name("muelle-notif-open".into())
                    .spawn(move || {
                        let _ = notifications::open_notification(
                            &app_id,
                            &app_name,
                            launch_uri.as_deref(),
                        );
                    });
            }
            Action::DismissNotif(id) => {
                self.dismissed.insert(id);
                save_persisted_state(self.cleared_before_unix, &self.dismissed);
                let visible_count = self.visible_notifs().len();
                let max_scroll = visible_count.saturating_sub(MAX_VISIBLE_NOTIFS);
                self.scroll = self.scroll.min(max_scroll);
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::OpenNotifSettings => {
                self.hide();
                radios::open_settings_uri("ms-settings:notifications");
            }
            Action::PrevPage => {
                self.step_calendar(-1);
                self.render(gfx)?;
            }
            Action::NextPage => {
                self.step_calendar(1);
                self.render(gfx)?;
            }
            Action::ZoomOutCalendar => {
                self.cal_view = match self.cal_view {
                    CalendarView::Days => CalendarView::Months,
                    CalendarView::Months => CalendarView::Years,
                    CalendarView::Years => CalendarView::Days,
                };
                self.render(gfx)?;
            }
            Action::GoToday => {
                let today = Local::now().date_naive();
                self.view_year = today.year();
                self.view_month = today.month();
                self.selected_date = today;
                self.cal_view = CalendarView::Days;
                self.render(gfx)?;
            }
            Action::SelectDate(date) => {
                self.selected_date = date;
                self.view_year = date.year();
                self.view_month = date.month();
                self.render(gfx)?;
            }
            Action::SelectMonth(month) => {
                self.view_month = month.clamp(1, 12);
                self.cal_view = CalendarView::Days;
                self.clamp_selected_day();
                self.render(gfx)?;
            }
            Action::SelectYear(year) => {
                self.view_year = year.clamp(1900, 2100);
                self.cal_view = CalendarView::Months;
                self.clamp_selected_day();
                self.render(gfx)?;
            }
            Action::OpenCalendarApp => {
                self.hide();
                radios::open_settings_uri("outlookcal:");
            }
        }
        Ok(())
    }

    fn clamp_selected_day(&mut self) {
        let day = self
            .selected_date
            .day()
            .min(days_in_month(self.view_year, self.view_month));
        if let Some(d) = NaiveDate::from_ymd_opt(self.view_year, self.view_month, day) {
            self.selected_date = d;
        }
    }

    fn step_calendar(&mut self, dir: i32) {
        match self.cal_view {
            CalendarView::Days => {
                if dir < 0 {
                    if self.view_month == 1 {
                        self.view_year = (self.view_year - 1).max(1900);
                        self.view_month = 12;
                    } else {
                        self.view_month -= 1;
                    }
                } else if self.view_month == 12 {
                    self.view_year = (self.view_year + 1).min(2100);
                    self.view_month = 1;
                } else {
                    self.view_month += 1;
                }
                self.clamp_selected_day();
            }
            CalendarView::Months => {
                self.view_year = (self.view_year + dir).clamp(1900, 2100);
                self.clamp_selected_day();
            }
            CalendarView::Years => {
                self.view_year = (self.view_year + dir * 10).clamp(1900, 2100);
                self.clamp_selected_day();
            }
        }
    }

    fn cursor_over_calendar(&self) -> bool {
        let mut pt = POINT::default();
        // SAFETY: Queries current pointer position and maps it into our own window client space.
        unsafe {
            if GetCursorPos(&mut pt).is_ok() && ScreenToClient(self.hwnd, &mut pt).as_bool() {
                return pt.y as f32 >= self.cal_top_px;
            }
        }
        false
    }

    pub fn on_scroll(&mut self, gfx: &Gfx, delta: i16) -> Result<()> {
        if self.cursor_over_calendar() {
            if delta < 0 {
                self.step_calendar(1);
                self.render(gfx)?;
            } else if delta > 0 {
                self.step_calendar(-1);
                self.render(gfx)?;
            }
            return Ok(());
        }
        let total = self.visible_notifs().len();
        if total <= MAX_VISIBLE_NOTIFS {
            return Ok(());
        }
        let max_scroll = total - MAX_VISIBLE_NOTIFS;
        let prev = self.scroll;
        if delta < 0 {
            self.scroll = (self.scroll + 1).min(max_scroll);
        } else if delta > 0 {
            self.scroll = self.scroll.saturating_sub(1);
        }
        if self.scroll != prev {
            self.render(gfx)?;
        }
        Ok(())
    }

    pub fn refresh_backdrops(&self, gfx: &Gfx) -> Result<()> {
        gfx.refresh_window_backdrops(self.hwnd, &self.root)?;
        Ok(())
    }

    pub fn reset_backdrops(&self, gfx: &Gfx) -> Result<()> {
        gfx.reset_window_backdrops(self.hwnd, &self.root)?;
        Ok(())
    }
}

impl Drop for NotificationCenter {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `NotificationCenter::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_grid_starts_on_monday_and_has_42_days() {
        let grid = calendar_grid(2026, 12);
        assert_eq!(grid[0].weekday(), chrono::Weekday::Mon);
        assert_eq!(grid.len(), 42);
        let Some(day) = NaiveDate::from_ymd_opt(2026, 12, 14) else {
            panic!("valid date");
        };
        assert!(grid.contains(&day));
    }

    #[test]
    fn relative_time_formats_sensibly() {
        assert_eq!(format_relative_time(1000, 1020), "Ahora");
        assert_eq!(format_relative_time(1000, 1300), "5 min");
        assert_eq!(format_relative_time(1000, 8200), "2 h");
        assert_eq!(format_relative_time(1000, 100_000), "Ayer");
    }

    #[test]
    fn decade_years_matches_windows_12_cell_grid() {
        let (start, grid) = decade_years(2026);
        assert_eq!(start, 2020);
        assert_eq!(grid[0], 2019);
        assert_eq!(grid[1], 2020);
        assert_eq!(grid[10], 2029);
        assert_eq!(grid[11], 2030);
    }

    #[test]
    fn has_unread_toasts_respects_dismissed_and_cleared_timestamp() {
        let mut dismissed = HashSet::new();
        assert!(!has_unread_toasts(&[], 0, &dismissed));
        assert!(has_unread_toasts(&[(1, 100)], 0, &dismissed));
        // Cleared at or after arrival hides older toasts.
        assert!(!has_unread_toasts(&[(1, 100)], 100, &dismissed));
        assert!(has_unread_toasts(&[(1, 100), (2, 101)], 100, &dismissed));
        // Dismissing the newer toast clears the indicator again.
        dismissed.insert(2);
        assert!(!has_unread_toasts(&[(1, 100), (2, 101)], 100, &dismissed));
    }
}
