//! macOS-style floating glass Low Battery alert banner anchored in the
//! top-right corner beneath the menu bar.
//!
//! Automatically appears whenever the PC is running on battery at or below
//! 20% (and re-alerts at 10% and 5% even if previously dismissed), updates its
//! live percentage as battery drains, and hides automatically the moment the
//! charger is plugged in.

use anyhow::Result;
use muelle_shell::{radios, system::Battery};
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::{
            Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_ARROW,
                LoadCursorW, RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetWindowPos, WM_LBUTTONUP,
                WM_MOUSEMOVE, WM_SETCURSOR, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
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

const WINDOW_CLASS: PCWSTR = w!("MuelleBatteryAlertWindow");
const WM_MOUSELEAVE: u32 = 0x02A3;

// Logical dimensions (scaled by monitor DPI).
const BANNER_W: f32 = 344.0;
const BANNER_H: f32 = 88.0;
const BANNER_R: f32 = 16.0;
const MARGIN_RIGHT: f32 = 12.0;
const MARGIN_TOP: f32 = 38.0;

/// Severity tiers for low-battery warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LowTier {
    /// 11%..=20%
    Low = 1,
    /// 6%..=10%
    VeryLow = 2,
    /// 0%..=5%
    Critical = 3,
}

impl LowTier {
    fn from_percent(percent: u8) -> Option<Self> {
        match percent {
            0..=5 => Some(Self::Critical),
            6..=10 => Some(Self::VeryLow),
            11..=20 => Some(Self::Low),
            _ => None,
        }
    }
}

/// Decision produced by `LowBatteryTracker::update`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatteryAlertAction {
    Show { percent: u8, critical: bool },
    Hide,
    NoChange,
}

/// Pure state machine tracking when the macOS-style low-battery alert should
/// appear, update, or hide.
#[derive(Debug, Default)]
pub struct LowBatteryTracker {
    dismissed_tier: Option<LowTier>,
    showing_percent: Option<u8>,
}

impl LowBatteryTracker {
    /// Evaluates the latest battery snapshot and returns the UI action to take.
    pub fn update(&mut self, battery: Option<Battery>) -> BatteryAlertAction {
        let Some(bat) = battery else {
            self.dismissed_tier = None;
            return if self.showing_percent.take().is_some() {
                BatteryAlertAction::Hide
            } else {
                BatteryAlertAction::NoChange
            };
        };

        if bat.charging {
            self.dismissed_tier = None;
            return if self.showing_percent.take().is_some() {
                BatteryAlertAction::Hide
            } else {
                BatteryAlertAction::NoChange
            };
        }

        if bat.percent >= 25 {
            self.dismissed_tier = None;
        }

        let Some(tier) = LowTier::from_percent(bat.percent) else {
            return if self.showing_percent.take().is_some() {
                BatteryAlertAction::Hide
            } else {
                BatteryAlertAction::NoChange
            };
        };

        // Already dismissed at this or a more severe tier?
        if let Some(dismissed) = self.dismissed_tier
            && tier <= dismissed
        {
            return BatteryAlertAction::NoChange;
        }

        let prev = self.showing_percent.replace(bat.percent);
        if prev == Some(bat.percent) {
            return BatteryAlertAction::NoChange;
        }
        BatteryAlertAction::Show {
            percent: bat.percent,
            critical: bat.percent <= 10,
        }
    }

    /// Records that the user dismissed the current alert so it won't reappear
    /// until battery drops to a lower tier or the charger is plugged in.
    pub fn dismiss(&mut self) {
        if let Some(pct) = self.showing_percent.take() {
            self.dismissed_tier = LowTier::from_percent(pct);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitAction {
    Dismiss,
    OpenBatterySettings,
}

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
    ink: Ink,
    pill_fill: Color,
    pill_hover: Color,
    badge_bg: Color,
    battery_accent: Color,
    battery_outline: Color,
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

fn palette(look: appearance::Look, critical: bool) -> Palette {
    let accent = if critical {
        rgba(255, 59, 48, 255) // macOS systemRed
    } else {
        rgba(255, 149, 0, 255) // macOS systemOrange
    };
    let badge_bg = if critical {
        rgba(255, 59, 48, if look.light { 34 } else { 48 })
    } else {
        rgba(255, 149, 0, if look.light { 34 } else { 48 })
    };
    let clear_glass = matches!(look.material, Material::Clear | Material::LiquidGlass)
        && look.glass.is_translucent();
    if look.light {
        Palette {
            ink: Ink::Dark,
            pill_fill: rgba(0, 0, 0, if clear_glass { 22 } else { 18 }),
            pill_hover: rgba(0, 0, 0, 36),
            badge_bg,
            battery_accent: accent,
            battery_outline: rgba(28, 28, 32, 190),
        }
    } else {
        Palette {
            ink: Ink::Light,
            pill_fill: rgba(255, 255, 255, if clear_glass { 30 } else { 26 }),
            pill_hover: rgba(255, 255, 255, 48),
            badge_bg,
            battery_accent: accent,
            battery_outline: rgba(255, 255, 255, 210),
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
    border: Option<(Color, f32)>,
) -> Result<()> {
    let c = &gfx.compositor;
    let geometry = c.CreateRoundedRectangleGeometry()?;
    let inset = border.map_or(0.0, |(_, t)| t * 0.5);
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
    if let Some((stroke, thickness)) = border {
        shape.SetStrokeBrush(&c.CreateColorBrushWithColor(stroke)?)?;
        shape.SetStrokeThickness(thickness)?;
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

unsafe extern "system" fn battery_alert_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            // SAFETY: Standard arrow cursor over the alert banner.
            unsafe {
                if let Ok(arrow) = LoadCursorW(None, IDC_ARROW) {
                    let _ = SetCursor(Some(arrow));
                }
            }
            return LRESULT(1);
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
            crate::app::battery_alert_hover(x, y);
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            crate::app::battery_alert_leave();
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_xy(l);
            crate::app::battery_alert_click(x, y);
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
                lpfnWndProc: Some(battery_alert_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

/// Floating macOS-style low battery alert window owned by `App`.
pub struct BatteryAlert {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    visible: bool,
    percent: u8,
    critical: bool,
    monitor: RECT,
    scale: f32,
    hovered: Option<HitAction>,
    hits: Vec<(HitRect, HitAction)>,
}

impl BatteryAlert {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Creates a topmost, non-activating borderless popup window.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle Low Battery"),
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
            percent: 20,
            critical: false,
            monitor: RECT::default(),
            scale: 1.0,
            hovered: None,
            hits: Vec::new(),
        })
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn refresh(&mut self, gfx: &Gfx) -> Result<()> {
        if self.visible {
            self.render(gfx)?;
        }
        Ok(())
    }

    pub fn show(
        &mut self,
        gfx: &Gfx,
        percent: u8,
        critical: bool,
        monitor: RECT,
        scale: f32,
    ) -> Result<()> {
        self.percent = percent;
        self.critical = critical;
        self.monitor = monitor;
        self.scale = scale;
        self.visible = true;
        self.render(gfx)
    }

    pub fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.hovered = None;
        // SAFETY: Hides our own popup window.
        unsafe {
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

    pub fn on_hover(&mut self, gfx: &Gfx, x: f32, y: f32) -> Result<()> {
        if !self.visible {
            return Ok(());
        }
        let next = self
            .hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, act)| *act);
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

    /// Handles a click on the banner. Returns `true` if the alert was dismissed.
    pub fn on_click(&mut self, x: f32, y: f32) -> bool {
        if !self.visible {
            return false;
        }
        let clicked = self
            .hits
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, act)| *act);
        match clicked {
            Some(HitAction::Dismiss) => {
                self.hide();
                true
            }
            Some(HitAction::OpenBatterySettings) => {
                self.hide();
                radios::open_settings_uri("ms-settings:powersleep");
                true
            }
            None => false,
        }
    }

    fn render(&mut self, gfx: &Gfx) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let w = px(BANNER_W);
        let h = px(BANNER_H);
        let r = px(BANNER_R);
        let look = appearance::current();
        if look.glass.has_backdrop() && muelle_shell::system::is_windows_11() {
            let _ = muelle_shell::system::enable_host_backdrop(self.hwnd.0 as isize);
        }
        let pal = palette(look, self.critical);

        self.hits.clear();
        self.root.SetSize(Vector2 { X: w, Y: h })?;
        let layers = self.root.Children()?;
        layers.RemoveAll()?;

        let panel = Theme::floating_panel(look, gfx, Vector2 { X: w, Y: h }, r, s)?;
        layers.InsertAtTop(&panel)?;

        // Left circular icon badge with a crisp macOS-style low-battery glyph.
        let badge_s = px(44.0);
        let badge_x = px(14.0);
        let badge_y = ((h - badge_s) * 0.5).round();
        add_rounded_rect(
            gfx,
            &layers,
            badge_x,
            badge_y,
            badge_s,
            badge_s,
            badge_s * 0.5,
            pal.badge_bg,
            None,
        )?;

        // Battery outline + terminal nub + low charge fill bar.
        let bat_w = px(24.0);
        let bat_h = px(13.0);
        let bat_x = badge_x + ((badge_s - bat_w - px(2.5)) * 0.5).round();
        let bat_y = badge_y + ((badge_s - bat_h) * 0.5).round();
        add_rounded_rect(
            gfx,
            &layers,
            bat_x,
            bat_y,
            bat_w,
            bat_h,
            px(3.5),
            rgba(0, 0, 0, 0),
            Some((pal.battery_outline, (1.4 * s).max(1.0))),
        )?;
        add_rounded_rect(
            gfx,
            &layers,
            bat_x + bat_w + px(1.0),
            bat_y + px(3.5),
            px(2.5),
            px(6.0),
            px(1.2),
            pal.battery_outline,
            None,
        )?;
        let inner_max = (bat_w - px(5.0)).max(px(4.0));
        let fill_w = (inner_max * (f32::from(self.percent.min(100)) / 100.0))
            .max(px(4.5))
            .min(inner_max);
        add_rounded_rect(
            gfx,
            &layers,
            bat_x + px(2.5),
            bat_y + px(2.5),
            fill_w,
            (bat_h - px(5.0)).max(px(4.0)),
            px(1.6),
            pal.battery_accent,
            None,
        )?;

        // Top-right close (`×`) button.
        let close_s = px(20.0);
        let close_x = w - close_s - px(10.0);
        let close_y = px(9.0);
        if self.hovered == Some(HitAction::Dismiss) {
            add_rounded_rect(
                gfx,
                &layers,
                close_x,
                close_y,
                close_s,
                close_s,
                close_s * 0.5,
                pal.pill_hover,
                None,
            )?;
        }
        let close_glyph = gfx.glyph_brush(&[('\u{E711}', 0.68)], s * 0.64, pal.ink)?;
        let close_vis = gfx.compositor.CreateSpriteVisual()?;
        close_vis.SetSize(Vector2 {
            X: close_glyph.width,
            Y: close_glyph.height,
        })?;
        close_vis.SetOffset(Vector3 {
            X: (close_x + (close_s - close_glyph.width) * 0.5).round(),
            Y: (close_y + (close_s - close_glyph.height) * 0.5).round(),
            Z: 0.0,
        })?;
        let cb: CompositionBrush = close_glyph.brush.cast()?;
        close_vis.SetBrush(&cb)?;
        layers.InsertAtTop(&close_vis)?;
        self.hits.push((
            HitRect {
                x: close_x - px(2.0),
                y: close_y - px(2.0),
                w: close_s + px(4.0),
                h: close_s + px(4.0),
            },
            HitAction::Dismiss,
        ));

        // Title + subtitle.
        let text_x = badge_x + badge_s + px(12.0);
        let text_w = (close_x - text_x - px(6.0)).max(px(120.0));
        let title_str = if self.critical {
            "Batería muy baja"
        } else {
            "Batería baja"
        };
        let title = gfx.text_brush_fitted(title_str, s, 12.5, true, pal.ink, text_w)?;
        let title_vis = gfx.compositor.CreateSpriteVisual()?;
        title_vis.SetSize(Vector2 {
            X: title.width,
            Y: title.height,
        })?;
        title_vis.SetOffset(Vector3 {
            X: text_x,
            Y: px(12.0),
            Z: 0.0,
        })?;
        let tb: CompositionBrush = title.brush.cast()?;
        title_vis.SetBrush(&tb)?;
        title_vis.SetOpacity(0.96)?;
        layers.InsertAtTop(&title_vis)?;

        let sub_str = if self.critical {
            format!("Queda {} % · Conecta el cargador ahora", self.percent)
        } else {
            format!("Queda {} % · Conecta el cargador pronto", self.percent)
        };
        let sub =
            gfx.text_brush_fitted(&sub_str, s, 10.8, false, pal.ink, w - text_x - px(14.0))?;
        let sub_vis = gfx.compositor.CreateSpriteVisual()?;
        sub_vis.SetSize(Vector2 {
            X: sub.width,
            Y: sub.height,
        })?;
        sub_vis.SetOffset(Vector3 {
            X: text_x,
            Y: px(31.0),
            Z: 0.0,
        })?;
        let sb: CompositionBrush = sub.brush.cast()?;
        sub_vis.SetBrush(&sb)?;
        sub_vis.SetOpacity(0.76)?;
        layers.InsertAtTop(&sub_vis)?;

        // Action pills ("Ajustes de batería…" and "Cerrar").
        let btn_y = px(54.0);
        let btn_h = px(22.0);
        let btn_r = px(7.0);

        let settings_w = px(126.0);
        let settings_fill = if self.hovered == Some(HitAction::OpenBatterySettings) {
            pal.pill_hover
        } else {
            pal.pill_fill
        };
        add_rounded_rect(
            gfx,
            &layers,
            text_x,
            btn_y,
            settings_w,
            btn_h,
            btn_r,
            settings_fill,
            None,
        )?;
        let s_lbl =
            gfx.text_brush_fitted("Ajustes de batería…", s, 10.2, false, pal.ink, settings_w)?;
        let s_vis = gfx.compositor.CreateSpriteVisual()?;
        s_vis.SetSize(Vector2 {
            X: s_lbl.width,
            Y: s_lbl.height,
        })?;
        s_vis.SetOffset(Vector3 {
            X: (text_x + (settings_w - s_lbl.width) * 0.5).round(),
            Y: (btn_y + (btn_h - s_lbl.height) * 0.5).round(),
            Z: 0.0,
        })?;
        let s_b: CompositionBrush = s_lbl.brush.cast()?;
        s_vis.SetBrush(&s_b)?;
        s_vis.SetOpacity(0.92)?;
        layers.InsertAtTop(&s_vis)?;
        self.hits.push((
            HitRect {
                x: text_x,
                y: btn_y,
                w: settings_w,
                h: btn_h,
            },
            HitAction::OpenBatterySettings,
        ));

        let dismiss_x = text_x + settings_w + px(8.0);
        let dismiss_w = px(62.0);
        let dismiss_fill = if self.hovered == Some(HitAction::Dismiss) {
            pal.pill_hover
        } else {
            pal.pill_fill
        };
        add_rounded_rect(
            gfx,
            &layers,
            dismiss_x,
            btn_y,
            dismiss_w,
            btn_h,
            btn_r,
            dismiss_fill,
            None,
        )?;
        let d_lbl = gfx.text_brush_fitted("Cerrar", s, 10.2, false, pal.ink, dismiss_w)?;
        let d_vis = gfx.compositor.CreateSpriteVisual()?;
        d_vis.SetSize(Vector2 {
            X: d_lbl.width,
            Y: d_lbl.height,
        })?;
        d_vis.SetOffset(Vector3 {
            X: (dismiss_x + (dismiss_w - d_lbl.width) * 0.5).round(),
            Y: (btn_y + (btn_h - d_lbl.height) * 0.5).round(),
            Z: 0.0,
        })?;
        let d_b: CompositionBrush = d_lbl.brush.cast()?;
        d_vis.SetBrush(&d_b)?;
        d_vis.SetOpacity(0.90)?;
        layers.InsertAtTop(&d_vis)?;
        self.hits.push((
            HitRect {
                x: dismiss_x,
                y: btn_y,
                w: dismiss_w,
                h: btn_h,
            },
            HitAction::Dismiss,
        ));

        let w_i = w as i32;
        let h_i = h as i32;
        let x = (self.monitor.right - w_i - px(MARGIN_RIGHT) as i32).max(self.monitor.left + 8);
        let y = self.monitor.top + px(MARGIN_TOP) as i32;

        // SAFETY: Positions and shows our own non-activating topmost banner.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w_i,
                h_i,
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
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

impl Drop for BatteryAlert {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `BatteryAlert::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bat(percent: u8, charging: bool) -> Option<Battery> {
        Some(Battery {
            percent,
            charging,
            saver: false,
        })
    }

    #[test]
    fn shows_on_low_battery_updates_percentage_and_hides_on_charge() {
        let mut tracker = LowBatteryTracker::default();
        assert_eq!(tracker.update(bat(50, false)), BatteryAlertAction::NoChange);
        assert_eq!(
            tracker.update(bat(20, false)),
            BatteryAlertAction::Show {
                percent: 20,
                critical: false
            }
        );
        // Same percent is a no-op.
        assert_eq!(tracker.update(bat(20, false)), BatteryAlertAction::NoChange);
        // Lower percent updates the banner.
        assert_eq!(
            tracker.update(bat(18, false)),
            BatteryAlertAction::Show {
                percent: 18,
                critical: false
            }
        );
        // User dismisses at 18% (Low tier): stays hidden until 10% (VeryLow tier).
        tracker.dismiss();
        assert_eq!(tracker.update(bat(15, false)), BatteryAlertAction::NoChange);
        assert_eq!(
            tracker.update(bat(10, false)),
            BatteryAlertAction::Show {
                percent: 10,
                critical: true
            }
        );
        // Plugging in hides immediately and resets dismissed state.
        assert_eq!(tracker.update(bat(10, true)), BatteryAlertAction::Hide);
        assert_eq!(tracker.update(bat(10, true)), BatteryAlertAction::NoChange);
        // Unplugging again at 10% alerts immediately.
        assert_eq!(
            tracker.update(bat(10, false)),
            BatteryAlertAction::Show {
                percent: 10,
                critical: true
            }
        );
    }

    #[test]
    fn alerts_immediately_if_started_already_low() {
        let mut tracker = LowBatteryTracker::default();
        assert_eq!(
            tracker.update(bat(14, false)),
            BatteryAlertAction::Show {
                percent: 14,
                critical: false
            }
        );
    }
}
