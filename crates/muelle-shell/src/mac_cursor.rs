//! Procedural, high-DPI, anti-aliased macOS-style system cursor engine.
//!
//! Renders crisp 4x4-supersampled SDF vector cursors into 32-bit BGRA `HCURSOR`
//! handles and applies them at runtime via `SetSystemCursor` without touching
//! the Windows registry. Calling [`restore`] or [`restore_unconditional`]
//! invokes `SPI_SETCURSORS` to restore the user's original Windows cursor
//! scheme immediately.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use muelle_config::{MAC_CURSOR_SIZE_RANGE, MacCursorStyle};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HCURSOR, HICON, ICONINFO, OCR_APPSTARTING, OCR_CROSS,
    OCR_HAND, OCR_IBEAM, OCR_NO, OCR_NORMAL, OCR_SIZEALL, OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE,
    OCR_SIZEWE, OCR_WAIT, SPI_SETCURSORS, SPIF_SENDCHANGE, SYSTEM_CURSOR_ID, SetSystemCursor,
    SystemParametersInfoW,
};
use windows::core::BOOL;

/// `OCR_HELP` (32651) — standard Windows help cursor ID.
const OCR_HELP_ID: u32 = 32651;

/// Active macOS cursor parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacCursorOptions {
    pub size: u32,
    pub style: MacCursorStyle,
    pub shadow: bool,
    pub accent: [u8; 3],
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static APPLIED: Mutex<Option<MacCursorOptions>> = Mutex::new(None);

/// Applies the procedural macOS cursor set system-wide at runtime.
/// No-op if the exact same options are already active.
pub fn apply(mut options: MacCursorOptions) -> bool {
    options.size = options
        .size
        .clamp(MAC_CURSOR_SIZE_RANGE.0, MAC_CURSOR_SIZE_RANGE.1);
    if let Ok(guard) = APPLIED.lock()
        && *guard == Some(options)
        && ACTIVE.load(Ordering::SeqCst)
    {
        return true;
    }

    let specs: [(SYSTEM_CURSOR_ID, CursorKind); 13] = [
        (OCR_NORMAL, CursorKind::Arrow),
        (OCR_IBEAM, CursorKind::IBeam),
        (OCR_HAND, CursorKind::Hand),
        (OCR_SIZENS, CursorKind::SizeNS),
        (OCR_SIZEWE, CursorKind::SizeWE),
        (OCR_SIZENWSE, CursorKind::SizeNWSE),
        (OCR_SIZENESW, CursorKind::SizeNESW),
        (OCR_SIZEALL, CursorKind::SizeAll),
        (OCR_CROSS, CursorKind::Cross),
        (OCR_NO, CursorKind::No),
        (OCR_WAIT, CursorKind::Wait),
        (OCR_APPSTARTING, CursorKind::AppStarting),
        (SYSTEM_CURSOR_ID(OCR_HELP_ID), CursorKind::Help),
    ];

    let mut any_ok = false;
    for (ocr_id, kind) in specs {
        let rendered = render_cursor(kind, options);
        if let Some(hicon) = create_hcursor(&rendered) {
            // SAFETY: `SetSystemCursor` takes ownership of `hicon` on success.
            let ok = unsafe { SetSystemCursor(HCURSOR(hicon.0), ocr_id).is_ok() };
            if ok {
                any_ok = true;
            } else {
                // SAFETY: Reclaims our own handle when `SetSystemCursor` rejected it.
                unsafe {
                    let _ = DestroyIcon(hicon);
                }
            }
        }
    }

    if any_ok {
        ACTIVE.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = APPLIED.lock() {
            *guard = Some(options);
        }
    }
    any_ok
}

/// Restores the user's original Windows cursor scheme if Muelle replaced it.
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Ok(mut guard) = APPLIED.lock() {
        *guard = None;
    }
    restore_unconditional();
}

/// Unconditionally reloads Windows' saved cursor scheme from the registry.
/// Used by the watchdog (`guard`) after an abnormal dock exit.
pub fn restore_unconditional() {
    // SAFETY: Standard Windows API call to reload the user's configured system cursors.
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETCURSORS, 0, None, SPIF_SENDCHANGE);
    }
}

#[derive(Clone, Copy, Debug)]
enum CursorKind {
    Arrow,
    IBeam,
    Hand,
    SizeNS,
    SizeWE,
    SizeNWSE,
    SizeNESW,
    SizeAll,
    Cross,
    No,
    Wait,
    AppStarting,
    Help,
}

struct RenderedCursor {
    size: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    /// Straight-alpha BGRA pixels (`size * size * 4`).
    bgra: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Rgba {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl Rgba {
    const TRANSPARENT: Self = Self {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    const fn from_u8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        }
    }
}

/// Porter-Duff `src` over `dst` in straight-alpha space.
fn over(dst: Rgba, src: Rgba) -> Rgba {
    let out_a = src.a + dst.a * (1.0 - src.a);
    if out_a <= 1e-5 {
        return Rgba::TRANSPARENT;
    }
    Rgba {
        r: (src.r * src.a + dst.r * dst.a * (1.0 - src.a)) / out_a,
        g: (src.g * src.a + dst.g * dst.a * (1.0 - src.a)) / out_a,
        b: (src.b * src.a + dst.b * dst.a * (1.0 - src.a)) / out_a,
        a: out_a,
    }
}

fn palette_for(kind: CursorKind, options: MacCursorOptions) -> (Rgba, Rgba) {
    let accent = Rgba::from_u8(options.accent[0], options.accent[1], options.accent[2], 255);
    let black = Rgba::from_u8(16, 16, 18, 255);
    let white = Rgba::from_u8(255, 255, 255, 255);
    match (kind, options.style) {
        // Classic macOS pointing hand is crisp white with a black outline.
        (CursorKind::Hand, MacCursorStyle::Classic | MacCursorStyle::Light) => (white, black),
        (CursorKind::Hand, MacCursorStyle::Accent) => (accent, white),
        (_, MacCursorStyle::Classic) => (black, white),
        (_, MacCursorStyle::Light) => (white, black),
        (_, MacCursorStyle::Accent) => (accent, white),
    }
}

fn render_cursor(kind: CursorKind, options: MacCursorOptions) -> RenderedCursor {
    let size = options.size;
    let (hx_f, hy_f) = hotspot_frac(kind);
    let hotspot_x = (hx_f * size as f32).round().clamp(0.0, (size - 1) as f32) as u32;
    let hotspot_y = (hy_f * size as f32).round().clamp(0.0, (size - 1) as f32) as u32;

    let (fill, border) = palette_for(kind, options);
    // Border thickness scales cleanly from ~1.5px at 32px up to ~2.4px at 64px.
    let stroke = (1.5_f32 / 32.0).max(1.25 / size as f32);
    let aa = 0.65 / size as f32;
    let shadow_blur = 0.045;

    let mut bgra = vec![0u8; (size * size * 4) as usize];
    for py in 0..size {
        for px in 0..size {
            // 4x4 stratified supersampling for ultra-clean vector edges.
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let u = (px as f32 + (sx as f32 + 0.5) * 0.25) / size as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) * 0.25) / size as f32;
                    let c = sample_cursor(
                        kind,
                        (u, v),
                        fill,
                        border,
                        stroke,
                        aa,
                        options.shadow,
                        shadow_blur,
                    );
                    acc_r += c.r * c.a;
                    acc_g += c.g * c.a;
                    acc_b += c.b * c.a;
                    acc_a += c.a;
                }
            }
            let a = (acc_a / 16.0).clamp(0.0, 1.0);
            let (r, g, b) = if a > 1e-4 {
                (
                    (acc_r / acc_a).clamp(0.0, 1.0),
                    (acc_g / acc_a).clamp(0.0, 1.0),
                    (acc_b / acc_a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            let idx = ((py * size + px) * 4) as usize;
            bgra[idx] = (b * 255.0).round() as u8;
            bgra[idx + 1] = (g * 255.0).round() as u8;
            bgra[idx + 2] = (r * 255.0).round() as u8;
            bgra[idx + 3] = (a * 255.0).round() as u8;
        }
    }

    RenderedCursor {
        size,
        hotspot_x,
        hotspot_y,
        bgra,
    }
}

fn hotspot_frac(kind: CursorKind) -> (f32, f32) {
    match kind {
        CursorKind::Arrow | CursorKind::AppStarting | CursorKind::Help => (0.12, 0.08),
        CursorKind::Hand => (0.40, 0.11),
        CursorKind::IBeam
        | CursorKind::SizeNS
        | CursorKind::SizeWE
        | CursorKind::SizeNWSE
        | CursorKind::SizeNESW
        | CursorKind::SizeAll
        | CursorKind::Cross
        | CursorKind::No
        | CursorKind::Wait => (0.50, 0.50),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Per-subpixel SDF shader takes coordinates, palette, stroke, antialiasing, and shadow parameters"
)]
fn sample_cursor(
    kind: CursorKind,
    p: (f32, f32),
    fill: Rgba,
    border: Rgba,
    stroke: f32,
    aa: f32,
    shadow: bool,
    shadow_blur: f32,
) -> Rgba {
    match kind {
        CursorKind::Wait => sample_beachball(
            p,
            (0.50, 0.50),
            0.34,
            stroke * 0.75,
            aa,
            shadow,
            shadow_blur,
        ),
        CursorKind::AppStarting => {
            let arrow =
                sample_sdf_shape(sd_arrow, p, fill, border, stroke, aa, shadow, shadow_blur);
            let ball = sample_beachball(
                p,
                (0.73, 0.73),
                0.18,
                stroke * 0.65,
                aa,
                shadow,
                shadow_blur * 0.7,
            );
            over(arrow, ball)
        }
        CursorKind::Help => {
            let arrow =
                sample_sdf_shape(sd_arrow, p, fill, border, stroke, aa, shadow, shadow_blur);
            let badge = sample_help_badge(
                p,
                (0.74, 0.74),
                0.17,
                stroke * 0.6,
                aa,
                shadow,
                shadow_blur * 0.7,
            );
            over(arrow, badge)
        }
        CursorKind::No => sample_not_allowed(p, stroke * 0.75, aa, shadow, shadow_blur),
        _ => sample_sdf_shape(
            |q| sd_shape(kind, q),
            p,
            fill,
            border,
            stroke,
            aa,
            shadow,
            shadow_blur,
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Generic SDF rasterizer takes shape function, palette, border, antialiasing, and shadow parameters"
)]
fn sample_sdf_shape(
    sdf: impl Fn((f32, f32)) -> f32,
    p: (f32, f32),
    fill: Rgba,
    border: Rgba,
    stroke: f32,
    aa: f32,
    shadow: bool,
    shadow_blur: f32,
) -> Rgba {
    let mut out = Rgba::TRANSPARENT;
    if shadow {
        let ds = sdf((p.0, p.1 - 0.032)) - stroke;
        if ds < shadow_blur {
            let t = (1.0 - (ds + shadow_blur * 0.25) / (shadow_blur * 1.25)).clamp(0.0, 1.0);
            let alpha = t * t * 0.34;
            out = over(
                out,
                Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: alpha,
                },
            );
        }
    }
    let d = sdf(p);
    let border_cov = smoothstep(stroke + aa, stroke - aa, d);
    if border_cov > 0.0 {
        out = over(
            out,
            Rgba {
                a: border.a * border_cov,
                ..border
            },
        );
    }
    let fill_cov = smoothstep(aa, -aa, d);
    if fill_cov > 0.0 {
        out = over(
            out,
            Rgba {
                a: fill.a * fill_cov,
                ..fill
            },
        );
    }
    out
}

fn sample_beachball(
    p: (f32, f32),
    center: (f32, f32),
    radius: f32,
    rim: f32,
    aa: f32,
    shadow: bool,
    shadow_blur: f32,
) -> Rgba {
    let mut out = Rgba::TRANSPARENT;
    if shadow {
        let ds = sd_circle((p.0, p.1 - 0.03), center, radius + rim);
        if ds < shadow_blur {
            let t = (1.0 - (ds + shadow_blur * 0.2) / (shadow_blur * 1.2)).clamp(0.0, 1.0);
            out = over(
                out,
                Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: t * t * 0.34,
                },
            );
        }
    }
    let d = sd_circle(p, center, radius);
    let rim_cov = smoothstep(rim + aa, rim - aa, d);
    if rim_cov > 0.0 {
        out = over(
            out,
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: rim_cov,
            },
        );
    }
    let disc_cov = smoothstep(aa, -aa, d);
    if disc_cov > 0.0 {
        let dx = p.0 - center.0;
        let dy = p.1 - center.1;
        let r_norm = (dx * dx + dy * dy).sqrt() / radius.max(1e-4);
        // Subtle macOS pinwheel swirl angle.
        let angle = dy.atan2(dx) + r_norm * 0.55 + std::f32::consts::PI;
        let slice = ((angle / (std::f32::consts::TAU / 6.0)).floor() as i32).rem_euclid(6);
        let slice_color = match slice {
            0 => Rgba::from_u8(255, 69, 58, 255),  // Red
            1 => Rgba::from_u8(255, 159, 10, 255), // Orange
            2 => Rgba::from_u8(255, 214, 10, 255), // Yellow
            3 => Rgba::from_u8(48, 209, 88, 255),  // Green
            4 => Rgba::from_u8(10, 132, 255, 255), // Blue
            _ => Rgba::from_u8(191, 90, 242, 255), // Purple
        };
        out = over(
            out,
            Rgba {
                a: disc_cov,
                ..slice_color
            },
        );
        // Soft top glossy highlight for the macOS glass beachball feel.
        let gloss_d = sd_circle(p, (center.0, center.1 - radius * 0.32), radius * 0.62);
        let gloss_cov = smoothstep(aa * 3.0, -aa * 2.0, gloss_d) * disc_cov * 0.28;
        if gloss_cov > 0.0 {
            out = over(
                out,
                Rgba {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: gloss_cov,
                },
            );
        }
    }
    out
}

fn sample_help_badge(
    p: (f32, f32),
    center: (f32, f32),
    radius: f32,
    rim: f32,
    aa: f32,
    shadow: bool,
    shadow_blur: f32,
) -> Rgba {
    let mut out = Rgba::TRANSPARENT;
    if shadow {
        let ds = sd_circle((p.0, p.1 - 0.025), center, radius + rim);
        if ds < shadow_blur {
            let t = (1.0 - (ds + shadow_blur * 0.2) / (shadow_blur * 1.2)).clamp(0.0, 1.0);
            out = over(
                out,
                Rgba {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: t * t * 0.32,
                },
            );
        }
    }
    let d = sd_circle(p, center, radius);
    let rim_cov = smoothstep(rim + aa, rim - aa, d);
    if rim_cov > 0.0 {
        out = over(
            out,
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: rim_cov,
            },
        );
    }
    let fill_cov = smoothstep(aa, -aa, d);
    if fill_cov > 0.0 {
        out = over(
            out,
            Rgba {
                a: fill_cov,
                ..Rgba::from_u8(10, 132, 255, 255)
            },
        );
        // Simple crisp "?" glyph inside the badge.
        let (cx, cy) = center;
        let q_top = sd_ring(p, (cx, cy - radius * 0.22), radius * 0.26, radius * 0.11);
        let q_mask = if p.1 > cy - radius * 0.15 && p.0 < cx {
            1.0
        } else {
            q_top
        };
        let q_stem = sd_capsule(
            p,
            (cx, cy - radius * 0.02),
            (cx, cy + radius * 0.16),
            radius * 0.10,
        );
        let q_dot = sd_circle(p, (cx, cy + radius * 0.44), radius * 0.11);
        let qd = q_mask.min(q_stem).min(q_dot);
        let q_cov = smoothstep(aa, -aa, qd) * fill_cov;
        if q_cov > 0.0 {
            out = over(
                out,
                Rgba {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: q_cov,
                },
            );
        }
    }
    out
}

fn sample_not_allowed(p: (f32, f32), rim: f32, aa: f32, shadow: bool, shadow_blur: f32) -> Rgba {
    let center = (0.50, 0.50);
    let r = 0.30;
    let thick = 0.055;
    let ring_and_slash = |q: (f32, f32)| {
        let ring = sd_ring(q, center, r, thick);
        let s = r * 0.70;
        let slash = sd_capsule(q, (0.50 - s, 0.50 - s), (0.50 + s, 0.50 + s), thick * 0.9);
        ring.min(slash)
    };
    sample_sdf_shape(
        ring_and_slash,
        p,
        Rgba::from_u8(229, 57, 53, 255),
        Rgba::from_u8(255, 255, 255, 255),
        rim,
        aa,
        shadow,
        shadow_blur,
    )
}

fn sd_shape(kind: CursorKind, p: (f32, f32)) -> f32 {
    match kind {
        CursorKind::Arrow | CursorKind::AppStarting | CursorKind::Help => sd_arrow(p),
        CursorKind::IBeam => sd_ibeam(p),
        CursorKind::Hand => sd_hand(p),
        CursorKind::SizeNS => sd_double_arrow(p, 0.0),
        CursorKind::SizeWE => sd_double_arrow(p, std::f32::consts::FRAC_PI_2),
        CursorKind::SizeNWSE => sd_double_arrow(p, -std::f32::consts::FRAC_PI_4),
        CursorKind::SizeNESW => sd_double_arrow(p, std::f32::consts::FRAC_PI_4),
        CursorKind::SizeAll => {
            sd_double_arrow(p, 0.0).min(sd_double_arrow(p, std::f32::consts::FRAC_PI_2))
        }
        CursorKind::Cross => sd_cross(p),
        CursorKind::No | CursorKind::Wait => sd_circle(p, (0.5, 0.5), 0.30),
    }
}

/// Iconic macOS pointer arrow polygon (tip at `(0.12, 0.08)`).
fn sd_arrow(p: (f32, f32)) -> f32 {
    const VERTS: [(f32, f32); 7] = [
        (0.12, 0.08),
        (0.12, 0.78),
        (0.30, 0.62),
        (0.43, 0.89),
        (0.54, 0.84),
        (0.41, 0.57),
        (0.64, 0.57),
    ];
    sd_polygon(p, &VERTS)
}

/// Crisp macOS I-beam text cursor.
fn sd_ibeam(p: (f32, f32)) -> f32 {
    let stem = sd_capsule(p, (0.50, 0.16), (0.50, 0.84), 0.028);
    let top_l = sd_capsule(p, (0.37, 0.14), (0.50, 0.16), 0.025);
    let top_r = sd_capsule(p, (0.50, 0.16), (0.63, 0.14), 0.025);
    let bot_l = sd_capsule(p, (0.37, 0.86), (0.50, 0.84), 0.025);
    let bot_r = sd_capsule(p, (0.50, 0.84), (0.63, 0.86), 0.025);
    stem.min(top_l).min(top_r).min(bot_l).min(bot_r)
}

/// Clean macOS pointing hand silhouette (index fingertip at `(0.40, 0.11)`).
fn sd_hand(p: (f32, f32)) -> f32 {
    let index = sd_capsule(p, (0.40, 0.17), (0.40, 0.55), 0.068);
    let middle = sd_capsule(p, (0.52, 0.42), (0.52, 0.62), 0.064);
    let ring = sd_capsule(p, (0.63, 0.46), (0.63, 0.65), 0.060);
    let pinky = sd_capsule(p, (0.73, 0.52), (0.73, 0.68), 0.055);
    let thumb = sd_capsule(p, (0.24, 0.50), (0.38, 0.72), 0.065);
    let palm = sd_polygon(
        p,
        &[
            (0.34, 0.52),
            (0.76, 0.54),
            (0.74, 0.82),
            (0.42, 0.84),
            (0.32, 0.70),
        ],
    );
    index.min(middle).min(ring).min(pinky).min(thumb).min(palm)
}

/// Double-headed macOS resize arrow rotated around `(0.50, 0.50)` by `angle`.
fn sd_double_arrow(p: (f32, f32), angle: f32) -> f32 {
    let (s, c) = angle.sin_cos();
    let dx = p.0 - 0.50;
    let dy = p.1 - 0.50;
    let q = (dx * c + dy * s + 0.50, -dx * s + dy * c + 0.50);
    let shaft = sd_capsule(q, (0.50, 0.24), (0.50, 0.76), 0.036);
    let top_head = sd_polygon(q, &[(0.50, 0.10), (0.34, 0.29), (0.66, 0.29)]);
    let bot_head = sd_polygon(q, &[(0.50, 0.90), (0.66, 0.71), (0.34, 0.71)]);
    shaft.min(top_head).min(bot_head)
}

/// Crisp precision crosshair.
fn sd_cross(p: (f32, f32)) -> f32 {
    let v = sd_capsule(p, (0.50, 0.15), (0.50, 0.85), 0.026);
    let h = sd_capsule(p, (0.15, 0.50), (0.85, 0.50), 0.026);
    v.min(h)
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn sd_circle(p: (f32, f32), center: (f32, f32), r: f32) -> f32 {
    let dx = p.0 - center.0;
    let dy = p.1 - center.1;
    (dx * dx + dy * dy).sqrt() - r
}

fn sd_ring(p: (f32, f32), center: (f32, f32), r: f32, half_thick: f32) -> f32 {
    sd_circle(p, center, r).abs() - half_thick
}

fn sd_capsule(p: (f32, f32), a: (f32, f32), b: (f32, f32), r: f32) -> f32 {
    let pax = p.0 - a.0;
    let pay = p.1 - a.1;
    let bax = b.0 - a.0;
    let bay = b.1 - a.1;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt() - r
}

/// Exact signed distance to a simple closed polygon (negative inside).
fn sd_polygon(p: (f32, f32), verts: &[(f32, f32)]) -> f32 {
    let n = verts.len();
    let mut d = f32::MAX;
    let mut sign = 1.0f32;
    let mut j = n - 1;
    for i in 0..n {
        let vi = verts[i];
        let vj = verts[j];
        let ex = vj.0 - vi.0;
        let ey = vj.1 - vi.1;
        let wx = p.0 - vi.0;
        let wy = p.1 - vi.1;
        let denom = ex * ex + ey * ey;
        let t = if denom > 1e-8 {
            ((wx * ex + wy * ey) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bx = wx - ex * t;
        let by = wy - ey * t;
        d = d.min(bx * bx + by * by);

        let c1 = p.1 >= vi.1;
        let c2 = p.1 < vj.1;
        let c3 = ex * wy > ey * wx;
        if (c1 && c2 && c3) || (!c1 && !c2 && !c3) {
            sign = -sign;
        }
        j = i;
    }
    sign * d.sqrt()
}

fn create_hcursor(cursor: &RenderedCursor) -> Option<HICON> {
    let side = cursor.size as i32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            biHeight: -side, // Top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: Creates a 32bpp DIB section and monochrome AND mask, builds an HCURSOR
    // via CreateIconIndirect, then frees both temporary GDI bitmaps.
    unsafe {
        let color_bmp: HBITMAP =
            CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(color_bmp.into());
            return None;
        }
        std::ptr::copy_nonoverlapping(cursor.bgra.as_ptr(), bits.cast::<u8>(), cursor.bgra.len());
        let mask_bmp: HBITMAP = CreateBitmap(side, side, 1, 1, None);
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(color_bmp.into());
            return None;
        }
        let info = ICONINFO {
            fIcon: BOOL(0), // FALSE => cursor
            xHotspot: cursor.hotspot_x,
            yHotspot: cursor.hotspot_y,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_arrow_has_opaque_interior_and_valid_hotspot() {
        let opts = MacCursorOptions {
            size: 32,
            style: MacCursorStyle::Classic,
            shadow: true,
            accent: [10, 132, 255],
        };
        let rendered = render_cursor(CursorKind::Arrow, opts);
        assert_eq!(rendered.size, 32);
        assert_eq!(rendered.bgra.len(), 32 * 32 * 4);
        assert!(rendered.hotspot_x < 32 && rendered.hotspot_y < 32);
        // Interior of arrow must be opaque, far corner must be transparent.
        let opaque_pixels = rendered
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 200)
            .count();
        assert!(opaque_pixels > 40);
        let corner_alpha = rendered.bgra[(31 * 32 + 31) * 4 + 3];
        assert_eq!(corner_alpha, 0);
    }

    #[test]
    fn accent_style_applies_accent_rgb_to_arrow_fill() {
        let opts = MacCursorOptions {
            size: 32,
            style: MacCursorStyle::Accent,
            shadow: false,
            accent: [10, 132, 255],
        };
        let rendered = render_cursor(CursorKind::Arrow, opts);
        let has_accent = rendered
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[3] == 255 && px[0] > 240 && px[1] > 120 && px[2] < 30);
        assert!(has_accent);
    }
}
