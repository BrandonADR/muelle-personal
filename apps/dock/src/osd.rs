//! Classic macOS-style floating glass HUD for volume and brightness changes.
//!
//! Click-through (`WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`), rendered with
//! DirectComposition + `HostBackdropBrush` matching Muelle's active theme, and
//! completely hidden (`SWP_HIDEWINDOW`) when idle so it uses zero CPU.

use anyhow::Result;
use muelle_shell::status::Volume;
use windows::{
    Foundation::TimeSpan,
    UI::{
        Color,
        Composition::{
            CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, KillTimer,
            RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SWP_SHOWWINDOW, SetTimer, SetWindowPos, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::{Interface, PCWSTR, h, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    appearance::{self, Material},
    gfx::{Gfx, Ink},
    scene::Theme,
};

const WINDOW_CLASS: PCWSTR = w!("MuelleOsdWindow");
const HIDE_TIMER: usize = 1;
const FADE_DONE_TIMER: usize = 2;

const HOLD_MS: u32 = 1400;
const FADE_MS: u32 = 260;

// Logical pixels (scaled by monitor DPI).
const HUD_SIDE: f32 = 200.0;
const HUD_RADIUS: f32 = 22.0;
const BOTTOM_OFFSET: f32 = 140.0;
const SEGMENTS: usize = 16;

/// What the HUD displays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsdKind {
    Volume(Volume),
    Brightness(u8),
    CapsLock(bool),
}

impl OsdKind {
    fn glyph(self) -> char {
        match self {
            Self::Volume(v) => {
                if v.muted {
                    '\u{E74F}' // Mute
                } else {
                    match v.level {
                        0 => '\u{E992}', // Volume0
                        1 => '\u{E993}', // Volume1
                        2 => '\u{E994}', // Volume2
                        _ => '\u{E995}', // Volume3
                    }
                }
            }
            Self::Brightness(_) => '\u{E706}', // Brightness sun
            Self::CapsLock(_) => '\u{E752}',
        }
    }

    fn filled_segments(self) -> usize {
        match self {
            Self::Volume(v) if v.muted => 0,
            Self::Volume(v) => segments_for_percent(v.percent),
            Self::Brightness(pct) => segments_for_percent(pct),
            Self::CapsLock(on) => {
                if on {
                    SEGMENTS
                } else {
                    0
                }
            }
        }
    }
}

/// Converts 0–100% into 0–16 macOS HUD segments.
#[must_use]
pub fn segments_for_percent(percent: u8) -> usize {
    (((u16::from(percent.min(100)) * SEGMENTS as u16) + 50) / 100).min(SEGMENTS as u16) as usize
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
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

fn palette(look: appearance::Look) -> (Color, Ink, Color, Color, Color) {
    let clear = look.material == Material::Clear && look.glass.is_translucent();
    let liquid = look.material == Material::LiquidGlass && look.glass.is_translucent();
    if look.light {
        (
            rgba(255, 255, 255, if liquid { 210 } else { 175 }),
            Ink::Dark,
            rgba(0, 0, 0, if liquid { 22 } else { 30 }),
            rgba(24, 24, 28, 232),
            rgba(0, 0, 0, 34),
        )
    } else {
        (
            rgba(255, 255, 255, if clear || liquid { 74 } else { 48 }),
            Ink::Light,
            rgba(0, 0, 0, if clear { 54 } else { 76 }),
            rgba(255, 255, 255, 242),
            rgba(255, 255, 255, if clear { 46 } else { 38 }),
        )
    }
}

unsafe extern "system" fn osd_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_TIMER {
        match w.0 {
            HIDE_TIMER => {
                crate::app::osd_begin_fade();
                return LRESULT(0);
            }
            FADE_DONE_TIMER => {
                crate::app::osd_finish_hide();
                return LRESULT(0);
            }
            _ => {}
        }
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
                lpfnWndProc: Some(osd_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

/// Floating glass HUD window owned by `App`.
pub struct Osd {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    visible: bool,
}

impl Osd {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Creates a click-through, topmost, non-activating popup window.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle HUD"),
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
        // SAFETY: `hwnd` is a live window owned by this thread; target lives in `Self`.
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = gfx.compositor.CreateContainerVisual()?;
        target.SetRoot(&root)?;
        Ok(Self {
            hwnd,
            _target: target,
            root,
            visible: false,
        })
    }

    pub fn show(&mut self, kind: OsdKind, gfx: &Gfx, monitor: RECT, scale: f32) -> Result<()> {
        let side = (HUD_SIDE * scale).round();
        let radius = (HUD_RADIUS * scale).round();
        let side_i = side as i32;
        let x = monitor.left + ((monitor.right - monitor.left) - side_i) / 2;
        let y = (monitor.bottom - (BOTTOM_OFFSET * scale).round() as i32 - side_i)
            .max(monitor.top + (24.0 * scale).round() as i32);

        // Cancel any pending fade-out.
        // SAFETY: Cancels timers on our own window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), FADE_DONE_TIMER);
        }
        let _ = self.root.StopAnimation(h!("Opacity"));
        self.root.SetOpacity(1.0)?;
        self.root.SetSize(Vector2 { X: side, Y: side })?;

        let look = appearance::current();
        let (border, ink, trough_fill, seg_on, seg_off) = palette(look);

        let layers = self.root.Children()?;
        layers.RemoveAll()?;

        // Use the Dock's exact GlassSurface material (Liquid Glass sheen/lens/rim,
        // Clear, Frosted, Light, Dark, or Solid fallback).
        let panel = Theme::floating_panel(look, gfx, Vector2 { X: side, Y: side }, radius, scale)?;
        layers.InsertAtTop(&panel)?;

        if let OsdKind::CapsLock(on) = kind {
            // macOS-style Caps Lock keycap with MacBook LED indicator + status pill.
            let key_side = (84.0 * scale).round();
            let key_x = ((side - key_side) / 2.0).round();
            let key_y = (30.0 * scale).round();
            let clear_glass = matches!(look.material, Material::Clear | Material::LiquidGlass)
                && look.glass.is_translucent();
            let key_fill = if !look.glass.is_translucent() {
                if look.light {
                    rgba(255, 255, 255, if on { 255 } else { 235 })
                } else {
                    rgba(58, 60, 66, if on { 255 } else { 235 })
                }
            } else if look.light {
                rgba(
                    255,
                    255,
                    255,
                    if clear_glass {
                        if on { 170 } else { 115 }
                    } else if on {
                        225
                    } else {
                        155
                    },
                )
            } else {
                rgba(
                    255,
                    255,
                    255,
                    if clear_glass {
                        if on { 34 } else { 18 }
                    } else if on {
                        48
                    } else {
                        24
                    },
                )
            };
            let key_border = if on { rgba(48, 209, 88, 220) } else { border };
            add_rounded_rect(
                gfx,
                &layers,
                key_x,
                key_y,
                key_side,
                key_side,
                (18.0 * scale).round(),
                key_fill,
                Some(key_border),
            )?;
            // LED indicator dot in the top-left of the keycap.
            let dot = (10.0 * scale).round();
            let dot_color = if on {
                rgba(48, 209, 88, 255)
            } else if look.light {
                rgba(0, 0, 0, 48)
            } else {
                rgba(255, 255, 255, 60)
            };
            add_rounded_rect(
                gfx,
                &layers,
                key_x + (12.0 * scale).round(),
                key_y + (12.0 * scale).round(),
                dot,
                dot,
                dot / 2.0,
                dot_color,
                None,
            )?;
            // Bold centered 'A' inside the keycap.
            let letter = gfx.text_brush_fitted("A", scale, 36.0, true, ink, key_side)?;
            let letter_vis = gfx.compositor.CreateSpriteVisual()?;
            letter_vis.SetSize(Vector2 {
                X: letter.width,
                Y: letter.height,
            })?;
            letter_vis.SetOffset(Vector3 {
                X: (key_x + (key_side - letter.width) / 2.0).round(),
                Y: (key_y + (key_side - letter.height) / 2.0 + 4.0 * scale).round(),
                Z: 0.0,
            })?;
            let lb: CompositionBrush = letter.brush.cast()?;
            letter_vis.SetBrush(&lb)?;
            letter_vis.SetOpacity(if on { 0.96 } else { 0.55 })?;
            layers.InsertAtTop(&letter_vis)?;

            // Label "Bloq Mayús".
            let title =
                gfx.text_brush_fitted("Bloq Mayús", scale, 13.0, true, ink, side - 24.0 * scale)?;
            let title_vis = gfx.compositor.CreateSpriteVisual()?;
            title_vis.SetSize(Vector2 {
                X: title.width,
                Y: title.height,
            })?;
            title_vis.SetOffset(Vector3 {
                X: ((side - title.width) / 2.0).round(),
                Y: (126.0 * scale).round(),
                Z: 0.0,
            })?;
            let tb: CompositionBrush = title.brush.cast()?;
            title_vis.SetBrush(&tb)?;
            title_vis.SetOpacity(0.92)?;
            layers.InsertAtTop(&title_vis)?;

            // Status pill ("Activado" / "Desactivado").
            let pill_w = (118.0 * scale).round();
            let pill_h = (24.0 * scale).round();
            let pill_x = ((side - pill_w) / 2.0).round();
            let pill_y = (154.0 * scale).round();
            let pill_fill = if on {
                rgba(48, 209, 88, 230)
            } else {
                trough_fill
            };
            add_rounded_rect(
                gfx,
                &layers,
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                pill_h / 2.0,
                pill_fill,
                None,
            )?;
            let status_txt = if on { "Activado" } else { "Desactivado" };
            let status_ink = if on { Ink::Light } else { ink };
            let st = gfx.text_brush_fitted(
                status_txt,
                scale,
                11.5,
                true,
                status_ink,
                pill_w - 12.0 * scale,
            )?;
            let st_vis = gfx.compositor.CreateSpriteVisual()?;
            st_vis.SetSize(Vector2 {
                X: st.width,
                Y: st.height,
            })?;
            st_vis.SetOffset(Vector3 {
                X: ((side - st.width) / 2.0).round(),
                Y: (pill_y + (pill_h - st.height) / 2.0).round(),
                Z: 0.0,
            })?;
            let sb: CompositionBrush = st.brush.cast()?;
            st_vis.SetBrush(&sb)?;
            st_vis.SetOpacity(if on { 0.98 } else { 0.78 })?;
            layers.InsertAtTop(&st_vis)?;
        } else {
            // Large centered macOS-style glyph in upper portion.
            let icon = gfx.glyph_brush(&[(kind.glyph(), 0.92)], scale * 4.8, ink)?;
            let icon_vis = gfx.compositor.CreateSpriteVisual()?;
            icon_vis.SetSize(Vector2 {
                X: icon.width,
                Y: icon.height,
            })?;
            icon_vis.SetOffset(Vector3 {
                X: ((side - icon.width) / 2.0).round(),
                Y: (34.0 * scale).round(),
                Z: 0.0,
            })?;
            let icon_brush: CompositionBrush = icon.brush.cast()?;
            icon_vis.SetBrush(&icon_brush)?;
            layers.InsertAtTop(&icon_vis)?;

            // 16-segment progress bar near the bottom.
            let bar_w = (160.0 * scale).round();
            let bar_h = (10.0 * scale).round();
            let bar_x = ((side - bar_w) / 2.0).round();
            let bar_y = (160.0 * scale).round();
            let pad = (2.0 * scale).round().max(1.0);
            add_rounded_rect(
                gfx,
                &layers,
                bar_x,
                bar_y,
                bar_w,
                bar_h,
                bar_h / 2.0,
                trough_fill,
                None,
            )?;

            let inner_w = bar_w - pad * 2.0;
            let inner_h = (bar_h - pad * 2.0).max(2.0);
            let gap = (2.0 * scale).round().max(1.0);
            let seg_w = ((inner_w - gap * (SEGMENTS as f32 - 1.0)) / SEGMENTS as f32).max(2.0);
            let filled = kind.filled_segments();
            for idx in 0..SEGMENTS {
                let sx = bar_x + pad + idx as f32 * (seg_w + gap);
                let color = if idx < filled { seg_on } else { seg_off };
                add_rounded_rect(
                    gfx,
                    &layers,
                    sx,
                    bar_y + pad,
                    seg_w,
                    inner_h,
                    inner_h / 2.0,
                    color,
                    None,
                )?;
            }
        }

        // SAFETY: Shows the HUD without activating or taking focus.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                side_i,
                side_i,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = SetTimer(Some(self.hwnd), HIDE_TIMER, HOLD_MS, None);
        }
        self.visible = true;
        Ok(())
    }

    pub fn begin_fade(&mut self, gfx: &Gfx) {
        // SAFETY: Stops the hold timer on our own window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), HIDE_TIMER);
        }
        if !self.visible {
            return;
        }
        if let Ok(anim) = gfx.compositor.CreateScalarKeyFrameAnimation() {
            let _ = anim.InsertKeyFrame(1.0, 0.0);
            let _ = anim.SetDuration(TimeSpan {
                Duration: i64::from(FADE_MS) * 10_000,
            });
            let _ = self.root.StartAnimation(h!("Opacity"), &anim);
        }
        // SAFETY: Arms the hide timer slightly after the opacity animation ends.
        unsafe {
            let _ = SetTimer(Some(self.hwnd), FADE_DONE_TIMER, FADE_MS + 30, None);
        }
    }

    pub fn hide(&mut self) {
        // SAFETY: Cancels timers and hides our own window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), HIDE_TIMER);
            let _ = KillTimer(Some(self.hwnd), FADE_DONE_TIMER);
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
        self.visible = false;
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

impl Drop for Osd {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `Osd::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_maps_to_sixteen_segments() {
        assert_eq!(segments_for_percent(0), 0);
        assert_eq!(segments_for_percent(6), 1);
        assert_eq!(segments_for_percent(50), 8);
        assert_eq!(segments_for_percent(100), 16);
    }
}
