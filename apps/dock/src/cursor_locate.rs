//! macOS-style "Shake mouse pointer to locate" floating click-through overlay.
//!
//! Completely hidden (`SWP_HIDEWINDOW`) with zero timers when idle. When a rapid
//! side-to-side mouse shake is detected, smoothly enlarges a crisp macOS-style
//! pointer locked onto the live cursor position, holds while shaking continues,
//! then shrinks back and hides cleanly.

use std::time::{Duration, Instant};

use anyhow::Result;
use windows::{
    UI::Composition::{
        CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, SpriteVisual,
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, WinRT::Composition::ICompositorDesktopInterop},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, HWND_TOPMOST, KillTimer,
            RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            SWP_SHOWWINDOW, SetTimer, SetWindowPos, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
            WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::{Interface, PCWSTR, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::gfx::Gfx;

const WINDOW_CLASS: PCWSTR = w!("MuelleCursorLocateWindow");
const ANIM_TIMER: usize = 1;
const FRAME_MS: u32 = 16;

const GROW_MS: f32 = 130.0;
const HOLD_MS: u64 = 650;
const SHRINK_MS: f32 = 210.0;

const MIN_SCALE: f32 = 0.28;
const MAX_SCALE: f32 = 1.0;
const CANVAS_SIDE: u32 = 148;
/// Matches the arrow tip offset in `Gfx::cursor_pointer_brush`.
const TIP_X_FRAC: f32 = 0.10;
const TIP_Y_FRAC: f32 = 0.08;

#[derive(Clone, Copy, Debug)]
enum Phase {
    Idle,
    Growing {
        started: Instant,
        hold_until: Instant,
    },
    Holding {
        hold_until: Instant,
    },
    Shrinking {
        started: Instant,
        from_scale: f32,
    },
}

fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

fn ease_in_quad(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    c * c
}

unsafe extern "system" fn cursor_locate_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && w.0 == ANIM_TIMER {
        crate::app::cursor_locate_tick();
        return LRESULT(0);
    }
    // SAFETY: Standard default window handling.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: Registers a lightweight click-through popup class for the process.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(cursor_locate_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

/// Click-through DirectComposition overlay for macOS-style cursor enlargement.
pub struct CursorLocate {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    sprite: SpriteVisual,
    phase: Phase,
    current_scale: f32,
    visible: bool,
}

impl CursorLocate {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Click-through, topmost, non-activating popup window.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle Cursor Locate"),
                WS_POPUP,
                0,
                0,
                CANVAS_SIDE as i32,
                CANVAS_SIDE as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )?
        };
        let interop: ICompositorDesktopInterop = gfx.compositor.cast()?;
        // SAFETY: `hwnd` is a live window owned by this thread; target lives in `Self`.
        let target = unsafe { interop.CreateDesktopWindowTarget(hwnd, true)? };
        let root = gfx.compositor.CreateContainerVisual()?;
        root.SetSize(Vector2 {
            X: CANVAS_SIDE as f32,
            Y: CANVAS_SIDE as f32,
        })?;
        target.SetRoot(&root)?;

        let brush = gfx.cursor_pointer_brush(CANVAS_SIDE)?;
        let sprite = gfx.compositor.CreateSpriteVisual()?;
        sprite.SetSize(Vector2 {
            X: CANVAS_SIDE as f32,
            Y: CANVAS_SIDE as f32,
        })?;
        sprite.SetCenterPoint(Vector3 {
            X: CANVAS_SIDE as f32 * TIP_X_FRAC,
            Y: CANVAS_SIDE as f32 * TIP_Y_FRAC,
            Z: 0.0,
        })?;
        let cb: CompositionBrush = brush.cast()?;
        sprite.SetBrush(&cb)?;
        root.Children()?.InsertAtTop(&sprite)?;

        Ok(Self {
            hwnd,
            _target: target,
            root,
            sprite,
            phase: Phase::Idle,
            current_scale: MIN_SCALE,
            visible: false,
        })
    }

    /// Triggered when the mouse shake detector detects (or sustains) a shake.
    pub fn on_shake(&mut self) -> Result<()> {
        let now = Instant::now();
        let hold_until = now + Duration::from_millis(HOLD_MS);
        self.phase = match self.phase {
            Phase::Idle => Phase::Growing {
                started: now,
                hold_until,
            },
            Phase::Growing { started, .. } => Phase::Growing {
                started,
                hold_until,
            },
            Phase::Holding { .. } => Phase::Holding { hold_until },
            Phase::Shrinking { .. } => Phase::Growing {
                started: now,
                hold_until,
            },
        };
        if !self.visible {
            self.visible = true;
            // SAFETY: Starts 60fps animation timer on our own window.
            unsafe {
                let _ = SetTimer(Some(self.hwnd), ANIM_TIMER, FRAME_MS, None);
            }
        }
        self.tick()
    }

    /// Advances the grow/hold/shrink animation and locks the tip to `GetCursorPos`.
    pub fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let scale = match self.phase {
            Phase::Idle => {
                self.hide();
                return Ok(());
            }
            Phase::Growing {
                started,
                hold_until,
            } => {
                let elapsed = now.duration_since(started).as_secs_f32() * 1000.0;
                if elapsed >= GROW_MS {
                    self.phase = Phase::Holding { hold_until };
                    MAX_SCALE
                } else {
                    let t = ease_out_cubic(elapsed / GROW_MS);
                    MIN_SCALE + (MAX_SCALE - MIN_SCALE) * t
                }
            }
            Phase::Holding { hold_until } => {
                if now >= hold_until {
                    self.phase = Phase::Shrinking {
                        started: now,
                        from_scale: self.current_scale,
                    };
                }
                MAX_SCALE
            }
            Phase::Shrinking {
                started,
                from_scale,
            } => {
                let elapsed = now.duration_since(started).as_secs_f32() * 1000.0;
                if elapsed >= SHRINK_MS {
                    self.hide();
                    return Ok(());
                }
                let t = ease_in_quad(elapsed / SHRINK_MS);
                from_scale + (MIN_SCALE - from_scale) * t
            }
        };

        self.current_scale = scale;
        let opacity = if matches!(self.phase, Phase::Shrinking { .. }) {
            ((scale - MIN_SCALE) / (MAX_SCALE - MIN_SCALE)).clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.sprite.SetScale(Vector3 {
            X: scale,
            Y: scale,
            Z: 1.0,
        })?;
        self.root.SetOpacity(opacity)?;

        let mut pt = POINT::default();
        // SAFETY: Reads current pointer position and moves our click-through overlay.
        unsafe {
            if GetCursorPos(&mut pt).is_ok() {
                let x = pt.x - (CANVAS_SIDE as f32 * TIP_X_FRAC).round() as i32;
                let y = pt.y - (CANVAS_SIDE as f32 * TIP_Y_FRAC).round() as i32;
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    CANVAS_SIDE as i32,
                    CANVAS_SIDE as i32,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE,
                );
            }
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        self.phase = Phase::Idle;
        self.current_scale = MIN_SCALE;
        if !self.visible {
            return;
        }
        self.visible = false;
        // SAFETY: Stops timer and hides our own overlay window.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), ANIM_TIMER);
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
}

impl Drop for CursorLocate {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `CursorLocate::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
