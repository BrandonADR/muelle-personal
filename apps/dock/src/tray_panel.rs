//! Compact macOS-style floating glass panel for hidden background tray apps
//! (the `^` / `<` overflow chevron in the menu bar).
//!
//! Uses Muelle's exact `Theme::floating_panel` glass surface (Frosted, Clear,
//! Liquid Glass, Light, Dark, or Solid fallback), works on both Windows 10 and
//! Windows 11, and stays completely hidden (`SWP_HIDEWINDOW`) when closed.

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::Result;
use muelle_shell::overflow_tray::{self, TrayApp, TrayClick, TrayTarget};
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::{
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE},
            WindowsAndMessaging::{
                CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW,
                GetForegroundWindow, HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW, PostMessageW,
                RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetTimer,
                SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_KEYDOWN, WM_LBUTTONDBLCLK,
                WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
                WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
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

const WINDOW_CLASS: PCWSTR = w!("MuelleTrayPanelWindow");
const WM_MOUSELEAVE: u32 = 0x02A3;
const TRAY_READY: u32 = WM_APP + 62;
const MENU_WATCH_TIMER: usize = 1;
const LIVE_REFRESH_TIMER: usize = 2;
/// Live polling interval while the panel is open so dynamic tray icons (e.g.
/// OpenVPN connecting -> connected, OBS recording) update in real time.
const LIVE_REFRESH_MS: u32 = 1_200;

// Compact logical dimensions matching Windows' native overflow flyout.
const PAD: f32 = 6.0;
const GAP: f32 = 2.0;
const TILE: f32 = 34.0;
const ICON_SIDE: f32 = 18.0;
const TILE_R: f32 = 8.0;
const PANEL_R: f32 = 12.0;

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

struct Palette {
    tile_hover: Color,
    ink: Ink,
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
    let translucent = look.glass.is_translucent();
    let clear_glass =
        matches!(look.material, Material::Clear | Material::LiquidGlass) && translucent;
    if look.light {
        Palette {
            tile_hover: if clear_glass {
                rgba(0, 0, 0, 24)
            } else {
                rgba(0, 0, 0, 18)
            },
            ink: Ink::Dark,
        }
    } else {
        Palette {
            tile_hover: if clear_glass {
                rgba(255, 255, 255, 36)
            } else {
                rgba(255, 255, 255, 32)
            },
            ink: Ink::Light,
        }
    }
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

fn lparam_xy(l: LPARAM) -> (f32, f32) {
    let x = (l.0 & 0xFFFF) as i16 as f32;
    let y = ((l.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

unsafe extern "system" fn tray_panel_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            if (w.0 & 0xFFFF) as u32 == WA_INACTIVE {
                crate::app::tray_panel_deactivate();
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            if w.0 as u16 == VK_ESCAPE.0 {
                crate::app::tray_panel_deactivate();
                return LRESULT(0);
            }
        }
        WM_MOUSEMOVE => {
            // SAFETY: Requests WM_MOUSELEAVE for our own popup window.
            unsafe {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
            let (x, y) = lparam_xy(l);
            crate::app::tray_panel_hover(x, y);
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            crate::app::tray_panel_leave();
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_xy(l);
            crate::app::tray_panel_click(x, y, TrayClick::Left);
            return LRESULT(0);
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = lparam_xy(l);
            crate::app::tray_panel_click(x, y, TrayClick::DoubleLeft);
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_xy(l);
            crate::app::tray_panel_click(x, y, TrayClick::Right);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            // SAFETY: Standard arrow cursor for interactive popup controls.
            unsafe {
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    let _ = SetCursor(Some(arrow));
                }
            }
            return LRESULT(1);
        }
        TRAY_READY => {
            crate::app::tray_panel_ready();
            return LRESULT(0);
        }
        WM_TIMER if w.0 == MENU_WATCH_TIMER => {
            crate::app::tray_panel_menu_tick();
            return LRESULT(0);
        }
        WM_TIMER if w.0 == LIVE_REFRESH_TIMER => {
            crate::app::tray_panel_refresh_tick();
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: Standard default window handling.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: Registers a lightweight popup window class for the process.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(tray_panel_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

fn grid_columns(count: usize) -> usize {
    match count {
        0 => 3,
        1..=4 => count,
        5..=9 => 3,
        10..=16 => 4,
        _ => 5,
    }
}

fn apps_changed(prev: &[TrayApp], next: &[TrayApp]) -> bool {
    if prev.len() != next.len() {
        return true;
    }
    prev.iter().zip(next).any(|(a, b)| {
        a.name != b.name
            || a.exe_path != b.exe_path
            || match (&a.icon, &b.icon) {
                (None, None) => false,
                (Some(ia), Some(ib)) => {
                    ia.width != ib.width || ia.height != ib.height || ia.bgra != ib.bgra
                }
                _ => true,
            }
    })
}

fn is_explorer_tray_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return true;
    }
    let mut buf = [0u16; 128];
    // SAFETY: Bounded read-only class name query on a live HWND.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let class = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        class.as_str(),
        "TopLevelWindowForOverflowXamlIsland"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
    )
}

/// Floating glass hidden-icons panel owned by `App`.
pub struct TrayPanel {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    visible: bool,
    closed_at: Option<Instant>,
    active_menu: Option<(TrayTarget, Instant)>,
    deactivated_during_refresh: bool,
    anchor: POINT,
    monitor: RECT,
    scale: f32,
    apps: Vec<TrayApp>,
    loading: bool,
    hovered: Option<usize>,
    hits: Vec<(HitRect, usize)>,
    pending: Option<Receiver<Vec<TrayApp>>>,
}

impl TrayPanel {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Creates a topmost borderless popup window for the hidden-icons panel.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle Hidden Icons"),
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
        let _ = muelle_shell::system::enable_host_backdrop(hwnd.0 as isize);
        let interop: ICompositorDesktopInterop = gfx.compositor.cast()?;
        // SAFETY: `hwnd` is a live window owned by this thread; target lives in `Self`.
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = gfx.compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        Ok(Self {
            hwnd,
            _target: target,
            root,
            visible: false,
            closed_at: None,
            active_menu: None,
            deactivated_during_refresh: false,
            anchor: POINT::default(),
            monitor: RECT::default(),
            scale: 1.0,
            apps: Vec::new(),
            loading: false,
            hovered: None,
            hits: Vec::new(),
            pending: None,
        })
    }

    pub fn toggle(&mut self, gfx: &Gfx, anchor: POINT, monitor: RECT, scale: f32) -> Result<()> {
        if self.visible {
            self.hide();
            return Ok(());
        }
        // Avoid immediately re-opening if the click on the `<` icon just deactivated us.
        if let Some(t) = self.closed_at
            && t.elapsed() < Duration::from_millis(220)
        {
            self.closed_at = None;
            return Ok(());
        }
        self.anchor = anchor;
        self.monitor = monitor;
        self.scale = scale;
        self.hovered = None;
        self.loading = self.apps.is_empty();
        self.visible = true;
        self.deactivated_during_refresh = false;
        self.request_refresh();
        self.render(gfx)?;
        // SAFETY: Focuses our own popup and starts live refresh polling while visible.
        unsafe {
            let _ = SetTimer(Some(self.hwnd), LIVE_REFRESH_TIMER, LIVE_REFRESH_MS, None);
            let _ = SetForegroundWindow(self.hwnd);
        }
        Ok(())
    }

    pub fn on_deactivate(&mut self) {
        // Keep the panel open while an app's right-click context menu is active
        // or while a Windows 11 overflow refresh is priming XAML icons.
        if self.active_menu.is_some() {
            return;
        }
        if self.pending.is_some() {
            self.deactivated_during_refresh = true;
            return;
        }
        self.hide();
    }

    pub fn on_refresh_tick(&mut self) {
        if !self.visible || self.active_menu.is_some() || self.pending.is_some() {
            return;
        }
        self.request_refresh();
    }

    pub fn on_menu_tick(&mut self) {
        let Some((target, guard_until)) = &self.active_menu else {
            // SAFETY: Stops unused timer on our own window.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), MENU_WATCH_TIMER);
            }
            return;
        };
        if Instant::now() < *guard_until {
            return;
        }
        if overflow_tray::is_popup_menu_open(target) {
            return;
        }
        // SAFETY: Checks whether our panel regained focus or the user clicked away.
        let fg = unsafe { GetForegroundWindow() };
        self.active_menu = None;
        // SAFETY: Stops the menu watch timer on our own window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), MENU_WATCH_TIMER);
        }
        if fg != self.hwnd {
            self.hide();
        } else if self.pending.is_none() {
            // Refresh immediately after an action from the app's context menu
            // (e.g. OpenVPN Connect/Disconnect) so icon state updates right away.
            self.request_refresh();
        }
    }

    pub fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.hovered = None;
        self.active_menu = None;
        self.deactivated_during_refresh = false;
        self.closed_at = Some(Instant::now());
        // SAFETY: Stops timers and hides our own popup window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), MENU_WATCH_TIMER);
            let _ = KillTimer(Some(self.hwnd), LIVE_REFRESH_TIMER);
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn request_refresh(&mut self) {
        self.deactivated_during_refresh = false;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        let hwnd_raw = self.hwnd.0 as isize;
        let _ = std::thread::Builder::new()
            .name("muelle-tray-panel".into())
            .spawn(move || {
                let apps = overflow_tray::list_hidden_icons();
                if tx.send(apps).is_ok() {
                    // SAFETY: Posts notification to our own live window.
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut _)),
                            TRAY_READY,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
    }

    pub fn on_ready(&mut self, gfx: &Gfx) -> Result<()> {
        let Some(rx) = self.pending.take() else {
            return Ok(());
        };
        let deactivated = std::mem::take(&mut self.deactivated_during_refresh);
        if let Ok(apps) = rx.try_recv() {
            let was_loading = self.loading;
            let changed = was_loading || apps_changed(&self.apps, &apps);
            self.apps = apps;
            self.loading = false;
            if let Some(idx) = self.hovered
                && idx >= self.apps.len()
            {
                self.hovered = None;
            }
            if self.visible {
                if self.active_menu.is_none() {
                    // SAFETY: Read-only foreground window query.
                    let fg = unsafe { GetForegroundWindow() };
                    if deactivated && fg != self.hwnd && !is_explorer_tray_window(fg) {
                        // The user clicked another application while our background
                        // refresh was in flight; dismiss instead of stealing focus back.
                        self.hide();
                        return Ok(());
                    }
                    if changed {
                        self.render(gfx)?;
                    }
                    if fg != self.hwnd {
                        // SAFETY: Reclaims focus after Windows 11 overflow priming so clicking outside dismisses us.
                        unsafe {
                            let _ = SetForegroundWindow(self.hwnd);
                        }
                    }
                } else if changed {
                    self.render(gfx)?;
                }
            }
        }
        Ok(())
    }

    pub fn on_hover(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        if !self.visible {
            return Ok(());
        }
        let next = self
            .hits
            .iter()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, idx)| *idx);
        if next != self.hovered {
            self.hovered = next;
            self.render(gfx)?;
        }
        Ok(())
    }

    pub fn on_leave(&mut self, gfx: &Gfx) -> Result<()> {
        if self.visible && self.hovered.is_some() {
            self.hovered = None;
            self.render(gfx)?;
        }
        Ok(())
    }

    pub fn on_click(&mut self, x: f32, y: f32, click: TrayClick) {
        if !self.visible {
            return;
        }
        let Some((_, idx)) = self.hits.iter().find(|(rect, _)| rect.contains(x, y)) else {
            return;
        };
        let Some(target) = self.apps.get(*idx).map(|app| app.target.clone()) else {
            return;
        };
        if click == TrayClick::Right {
            // Keep the panel open while the app displays its native right-click menu.
            self.active_menu = Some((target.clone(), Instant::now() + Duration::from_millis(700)));
            // SAFETY: Lightweight timer on our own window while the context menu is open.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), MENU_WATCH_TIMER, 200, None);
            }
            overflow_tray::invoke_icon(&target, TrayClick::Right);
        } else {
            self.hide();
            overflow_tray::invoke_icon(&target, click);
        }
    }

    fn render(&mut self, gfx: &Gfx) -> Result<()> {
        let s = self.scale;
        let pad = (PAD * s).round();
        let gap = (GAP * s).round();
        let tile = (TILE * s).round();
        let tile_r = (TILE_R * s).round();
        let panel_r = (PANEL_R * s).round();
        let icon_side = (ICON_SIDE * s).round();

        let count = self.apps.len();
        let cols = grid_columns(count);
        let rows = if count == 0 { 1 } else { count.div_ceil(cols) };

        let panel_w = pad * 2.0 + cols as f32 * tile + (cols.saturating_sub(1)) as f32 * gap;
        let grid_h = if count == 0 {
            (36.0 * s).round()
        } else {
            rows as f32 * tile + (rows.saturating_sub(1)) as f32 * gap
        };
        let panel_h = pad * 2.0 + grid_h;

        let margin = (8.0 * s).round() as i32;
        let w_i = panel_w.round() as i32;
        let h_i = panel_h.round() as i32;
        let x = (self.anchor.x - w_i / 2)
            .max(self.monitor.left + margin)
            .min(self.monitor.right - w_i - margin);
        let y = self
            .anchor
            .y
            .max(self.monitor.top + margin)
            .min(self.monitor.bottom - h_i - margin);

        let look = appearance::current();
        let pal = palette(look);

        self.hits.clear();
        self.root.SetSize(Vector2 {
            X: panel_w,
            Y: panel_h,
        })?;
        let layers = self.root.Children()?;
        layers.RemoveAll()?;

        let panel = Theme::floating_panel(
            look,
            gfx,
            Vector2 {
                X: panel_w,
                Y: panel_h,
            },
            panel_r,
            s,
        )?;
        layers.InsertAtTop(&panel)?;

        if count == 0 {
            let msg = if self.loading {
                "Cargando..."
            } else {
                "Sin iconos"
            };
            let label = gfx.text_brush_fitted(msg, s, 11.5, false, pal.ink, panel_w - pad * 2.0)?;
            let vis = gfx.compositor.CreateSpriteVisual()?;
            vis.SetSize(Vector2 {
                X: label.width,
                Y: label.height,
            })?;
            vis.SetOffset(Vector3 {
                X: ((panel_w - label.width) / 2.0).round(),
                Y: (pad + (grid_h - label.height) / 2.0).round(),
                Z: 0.0,
            })?;
            let b: CompositionBrush = label.brush.cast()?;
            vis.SetBrush(&b)?;
            vis.SetOpacity(0.68)?;
            layers.InsertAtTop(&vis)?;
        } else {
            for (idx, app) in self.apps.iter().enumerate() {
                let col = idx % cols;
                let row = idx / cols;
                let tx = pad + col as f32 * (tile + gap);
                let ty = pad + row as f32 * (tile + gap);
                let is_hovered = self.hovered == Some(idx);

                // Clean unboxed look: only draw a soft highlight pill on hover.
                if is_hovered {
                    add_rounded_rect(
                        gfx,
                        &layers,
                        tx,
                        ty,
                        tile,
                        tile,
                        tile_r,
                        pal.tile_hover,
                        None,
                    )?;
                }

                if let Some(icon) = &app.icon {
                    if let Ok(brush) = gfx.icon_brush(icon, icon_side.max(16.0) as u32) {
                        let vis = gfx.compositor.CreateSpriteVisual()?;
                        vis.SetSize(Vector2 {
                            X: icon_side,
                            Y: icon_side,
                        })?;
                        vis.SetOffset(Vector3 {
                            X: (tx + (tile - icon_side) / 2.0).round(),
                            Y: (ty + (tile - icon_side) / 2.0).round(),
                            Z: 0.0,
                        })?;
                        let b: CompositionBrush = brush.cast()?;
                        vis.SetBrush(&b)?;
                        layers.InsertAtTop(&vis)?;
                    }
                } else {
                    let fallback = gfx.glyph_brush(&[('\u{E71D}', 1.0)], s, pal.ink)?;
                    let vis = gfx.compositor.CreateSpriteVisual()?;
                    vis.SetSize(Vector2 {
                        X: fallback.width,
                        Y: fallback.height,
                    })?;
                    vis.SetOffset(Vector3 {
                        X: (tx + (tile - fallback.width) / 2.0).round(),
                        Y: (ty + (tile - fallback.height) / 2.0).round(),
                        Z: 0.0,
                    })?;
                    let b: CompositionBrush = fallback.brush.cast()?;
                    vis.SetBrush(&b)?;
                    vis.SetOpacity(0.82)?;
                    layers.InsertAtTop(&vis)?;
                }

                self.hits.push((
                    HitRect {
                        x: tx,
                        y: ty,
                        w: tile,
                        h: tile,
                    },
                    idx,
                ));
            }
        }

        // SAFETY: Positions and shows our own popup window without stealing focus from an active menu.
        unsafe {
            let flags = if self.active_menu.is_some() {
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOZORDER
            } else {
                SWP_SHOWWINDOW
            };
            let _ = SetWindowPos(
                self.hwnd,
                if self.active_menu.is_some() {
                    None
                } else {
                    Some(HWND_TOPMOST)
                },
                x,
                y,
                w_i,
                h_i,
                flags,
            );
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

impl Drop for TrayPanel {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `TrayPanel::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muelle_shell::icons::IconImage;

    fn sample_app(pixel: [u8; 4]) -> TrayApp {
        TrayApp {
            name: "OpenVPN GUI".to_owned(),
            exe_path: Some("C:\\Program Files\\OpenVPN\\bin\\openvpn-gui.exe".to_owned()),
            icon: Some(IconImage {
                width: 1,
                height: 1,
                bgra: pixel.to_vec(),
            }),
            target: TrayTarget::Win11 {
                name: "OpenVPN GUI".to_owned(),
                exe_path: None,
            },
        }
    }

    #[test]
    fn apps_changed_detects_live_icon_pixel_updates() {
        let yellow = vec![sample_app([0, 200, 255, 255])];
        let yellow_again = vec![sample_app([0, 200, 255, 255])];
        let green = vec![sample_app([0, 220, 40, 255])];

        assert!(!apps_changed(&yellow, &yellow_again));
        assert!(apps_changed(&yellow, &green));
    }
}
