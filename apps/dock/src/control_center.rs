//! macOS-style glass Control Center panel anchored beneath the menu bar.
//!
//! Includes:
//! - Wi-Fi & Bluetooth toggles + expandable macOS-style sub-panels (also
//!   opened directly by clicking the Wi-Fi / Bluetooth icons on the menu bar)
//! - Inline Wi-Fi password entry and direct connection via Windows Native Wi-Fi
//! - Airplane Mode & Night Light toggles
//! - Power Mode segmented selector (Efficiency / Balanced / Performance)
//! - Interactive Brightness & Volume capsule sliders (plus mute toggle)
//! - Audio Output & Input device switcher

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use muelle_shell::{
    audio_devices::{self, Device as AudioDevice, Flow as AudioFlow},
    bluetooth::{self, BluetoothDevice},
    brightness, night_light,
    power_mode::{self, PowerMode},
    radios,
    status::{self, Volume},
    wifi::{self, ConnectResult, WifiAuth, WifiNetwork},
};
use windows::{
    UI::{
        Color,
        Composition::{
            CompositionBrush, ContainerVisual, Desktop::DesktopWindowTarget, VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::{
            DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
            LibraryLoader::GetModuleHandleW,
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::{
            Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, VK_ESCAPE},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IDC_ARROW,
                LoadCursorW, PostMessageW, RegisterClassW, SWP_HIDEWINDOW, SWP_NOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor,
                SetForegroundWindow, SetWindowPos, WA_INACTIVE, WM_ACTIVATE, WM_APP,
                WM_CAPTURECHANGED, WM_CHAR, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
                WM_SETCURSOR, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
                WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::{Interface, PCWSTR, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    appearance,
    gfx::{Gfx, Ink},
    scene::Theme,
};

const WINDOW_CLASS: PCWSTR = w!("MuelleControlCenterWindow");
/// Posted by background worker threads when async updates are queued on `rx`.
const STATE_READY: u32 = WM_APP + 60;
const CF_UNICODETEXT: u32 = 13;

// Logical dimensions (scaled by monitor DPI).
const PANEL_W: f32 = 340.0;
const PAD: f32 = 12.0;
const GAP: f32 = 10.0;
const CARD_R: f32 = 18.0;
const TOP_ROW_H: f32 = 114.0;
const POWER_CARD_H: f32 = 58.0;
const SLIDER_CARD_H: f32 = 62.0;
const AUDIO_HEADER_H: f32 = 36.0;
const AUDIO_ROW_H: f32 = 30.0;
const MAX_AUDIO_ROWS: usize = 6;
const SUB_HEADER_H: f32 = 40.0;
const SUB_SECTION_H: f32 = 24.0;
const SUB_ROW_H: f32 = 36.0;
const SUB_FOOTER_H: f32 = 34.0;
const PW_CARD_H: f32 = 126.0;
const MAX_SUB_ROWS: usize = 8;

/// Which view the Control Center opens to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelView {
    Main,
    Wifi,
    Bluetooth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioTab {
    Output,
    Input,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragTarget {
    Brightness,
    Volume,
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

#[derive(Clone, Debug)]
enum Action {
    BackToMain,
    ToggleWifi,
    OpenWifiView,
    ScanWifi,
    ConnectWifi(usize),
    DisconnectWifi,
    TogglePasswordMask,
    SubmitWifiPassword,
    CancelWifiPassword,
    OpenWifiSettings,
    ToggleBluetooth,
    OpenBluetoothView,
    RefreshBluetooth,
    OpenBluetoothSettings,
    ToggleAirplane,
    ToggleNightLight,
    SetPower(PowerMode),
    BrightnessSlider(HitRect),
    ToggleMute,
    VolumeSlider(HitRect),
    SelectTab(AudioTab),
    SelectDevice(String),
}

struct AsyncUpdate {
    radios: Option<radios::RadioStates>,
    brightness: Option<Option<u8>>,
    wifi_networks: Option<Vec<WifiNetwork>>,
    bt_devices: Option<Vec<BluetoothDevice>>,
    wifi_status: Option<Option<String>>,
    clear_password_prompt: bool,
    wifi_connecting: Option<bool>,
}

struct State {
    view: PanelView,
    wifi_on: bool,
    bluetooth_on: bool,
    airplane_on: bool,
    night_light_on: bool,
    power: Option<PowerMode>,
    brightness: Option<u8>,
    volume: Volume,
    tab: AudioTab,
    outputs: Vec<AudioDevice>,
    inputs: Vec<AudioDevice>,
    wifi_networks: Vec<WifiNetwork>,
    wifi_loading: bool,
    wifi_connecting: bool,
    wifi_status: Option<String>,
    wifi_password_target: Option<WifiNetwork>,
    wifi_password_input: String,
    wifi_password_visible: bool,
    bt_devices: Vec<BluetoothDevice>,
    bt_loading: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            view: PanelView::Main,
            wifi_on: false,
            bluetooth_on: false,
            airplane_on: false,
            night_light_on: false,
            power: None,
            brightness: None,
            volume: Volume {
                muted: false,
                level: 2,
                percent: 50,
            },
            tab: AudioTab::Output,
            outputs: Vec::new(),
            inputs: Vec::new(),
            wifi_networks: Vec::new(),
            wifi_loading: false,
            wifi_connecting: false,
            wifi_status: None,
            wifi_password_target: None,
            wifi_password_input: String::new(),
            wifi_password_visible: false,
            bt_devices: Vec::new(),
            bt_loading: false,
        }
    }
}

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

fn wifi_signal_glyph(signal: u8) -> char {
    match signal {
        0..=25 => '\u{E872}',
        26..=50 => '\u{E873}',
        51..=75 => '\u{E874}',
        _ => '\u{E701}',
    }
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(hmem: *mut std::ffi::c_void) -> *const u16;
        fn GlobalUnlock(hmem: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: Standard Win32 clipboard UTF-16 read, always balanced with GlobalUnlock/CloseClipboard.
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return None;
        }
        let result = GetClipboardData(CF_UNICODETEXT).ok().and_then(|handle| {
            let ptr = GlobalLock(handle.0);
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while len < 128 && *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let text = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(handle.0);
            Some(text)
        });
        let _ = CloseClipboard();
        result
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Places an independent floating glass card using the active Dock appearance"
)]
fn add_floating_card(
    look: appearance::Look,
    gfx: &Gfx,
    layers: &VisualCollection,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    scale: f32,
) -> Result<()> {
    let card = Theme::floating_panel(
        look,
        gfx,
        Vector2 {
            X: width,
            Y: height,
        },
        radius.min(width / 2.0).min(height / 2.0),
        scale,
    )?;
    card.SetOffset(Vector3 {
        X: x.round(),
        Y: y.round(),
        Z: 0.0,
    })?;
    layers.InsertAtTop(&card)?;
    Ok(())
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

struct Palette {
    pill_off: Color,
    row_active: Color,
    input_fill: Color,
    trough: Color,
    slider_fill: Color,
    ink: Ink,
    accent_blue: Color,
    accent_orange: Color,
    accent_amber: Color,
    accent_green: Color,
}

fn palette(look: appearance::Look) -> Palette {
    if !look.glass.is_translucent() {
        return if look.light {
            Palette {
                pill_off: rgba(0, 0, 0, 20),
                row_active: rgba(0, 122, 255, 28),
                input_fill: rgba(255, 255, 255, 255),
                trough: rgba(0, 0, 0, 26),
                slider_fill: rgba(255, 255, 255, 255),
                ink: Ink::Dark,
                accent_blue: rgba(0, 122, 255, 245),
                accent_orange: rgba(255, 149, 0, 245),
                accent_amber: rgba(255, 179, 0, 245),
                accent_green: rgba(52, 199, 89, 235),
            }
        } else {
            Palette {
                pill_off: rgba(255, 255, 255, 32),
                row_active: rgba(10, 132, 255, 56),
                input_fill: rgba(34, 36, 42, 255),
                trough: rgba(0, 0, 0, 96),
                slider_fill: rgba(255, 255, 255, 240),
                ink: Ink::Light,
                accent_blue: rgba(10, 132, 255, 245),
                accent_orange: rgba(255, 159, 10, 245),
                accent_amber: rgba(255, 196, 20, 245),
                accent_green: rgba(48, 209, 88, 235),
            }
        };
    }
    if look.light {
        Palette {
            pill_off: rgba(0, 0, 0, 22),
            row_active: rgba(0, 122, 255, 28),
            input_fill: rgba(255, 255, 255, 220),
            trough: rgba(0, 0, 0, 26),
            slider_fill: rgba(255, 255, 255, 245),
            ink: Ink::Dark,
            accent_blue: rgba(0, 122, 255, 245),
            accent_orange: rgba(255, 149, 0, 245),
            accent_amber: rgba(255, 179, 0, 245),
            accent_green: rgba(52, 199, 89, 235),
        }
    } else {
        Palette {
            pill_off: rgba(255, 255, 255, 32),
            row_active: rgba(10, 132, 255, 56),
            input_fill: rgba(0, 0, 0, 96),
            trough: rgba(0, 0, 0, 72),
            slider_fill: rgba(255, 255, 255, 235),
            ink: Ink::Light,
            accent_blue: rgba(10, 132, 255, 245),
            accent_orange: rgba(255, 159, 10, 245),
            accent_amber: rgba(255, 196, 20, 245),
            accent_green: rgba(48, 209, 88, 235),
        }
    }
}

unsafe extern "system" fn cc_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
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
                crate::app::control_center_dismiss();
            }
            return LRESULT(0);
        }
        WM_KEYDOWN if w.0 as u16 == VK_ESCAPE.0 => {
            crate::app::control_center_escape();
            return LRESULT(0);
        }
        WM_CHAR => {
            crate::app::control_center_char(w.0 as u16);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = at();
            crate::app::control_center_press(x, y);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let (x, y) = at();
            crate::app::control_center_move(x, y);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            crate::app::control_center_release();
            return LRESULT(0);
        }
        WM_CAPTURECHANGED => {
            crate::app::control_center_release();
            return LRESULT(0);
        }
        STATE_READY => {
            crate::app::control_center_refresh_async(w.0, l.0);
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
        // SAFETY: Registers the Control Center popup window class once.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(cc_proc),
                hInstance: instance.into(),
                lpszClassName: WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }
    });
}

fn notify_ui(hwnd_raw: isize) {
    // SAFETY: Posts a wake-up message to our own Control Center window.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(hwnd_raw as *mut _)),
            STATE_READY,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// Interactive macOS-style Control Center popup owned by `App`.
pub struct ControlCenter {
    hwnd: HWND,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    visible: bool,
    closed_at: Option<Instant>,
    closed_view: Option<PanelView>,
    monitor: RECT,
    scale: f32,
    state: State,
    hits: Vec<(HitRect, Action)>,
    drag: Option<(DragTarget, HitRect)>,
    last_brightness_sent: Option<Instant>,
    tx: Sender<AsyncUpdate>,
    rx: Receiver<AsyncUpdate>,
}

impl ControlCenter {
    pub fn new(gfx: &Gfx) -> Result<Self> {
        register_class();
        // SAFETY: Creates an interactive topmost popup window with DirectComposition.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
                WINDOW_CLASS,
                w!("Muelle Control Center"),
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
        Ok(Self {
            hwnd,
            _target: target,
            root,
            visible: false,
            closed_at: None,
            closed_view: None,
            monitor: RECT::default(),
            scale: 1.0,
            state: State::default(),
            hits: Vec::new(),
            drag: None,
            last_brightness_sent: None,
            tx,
            rx,
        })
    }

    /// Toggles the panel below the menu bar on `monitor`, opening directly to `view`.
    pub fn toggle(&mut self, gfx: &Gfx, view: PanelView, monitor: RECT, scale: f32) -> Result<()> {
        if self.visible {
            if self.state.view == view {
                self.hide();
                return Ok(());
            }
            // Switching directly between Main / Wi-Fi / Bluetooth while open.
            self.monitor = monitor;
            self.scale = scale;
            self.state.view = view;
            self.clear_password_prompt();
            self.state.wifi_status = None;
            match view {
                PanelView::Wifi => self.spawn_wifi_refresh(false),
                PanelView::Bluetooth => self.spawn_bluetooth_refresh(),
                PanelView::Main => self.spawn_async_read(),
            }
            self.resize_if_visible();
            self.render(gfx)?;
            return Ok(());
        }
        // Avoid immediately reopening the same view if the user clicked its own
        // menu bar icon that just caused WA_INACTIVE a few milliseconds ago.
        if self.closed_view == Some(view)
            && self
                .closed_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(220))
        {
            return Ok(());
        }
        self.monitor = monitor;
        self.scale = scale;
        self.state.view = view;
        self.clear_password_prompt();
        self.state.wifi_status = None;
        self.read_fast_state();
        self.spawn_async_read();
        if view == PanelView::Wifi {
            self.state.wifi_loading = true;
        } else if view == PanelView::Bluetooth {
            self.state.bt_loading = true;
        }
        self.render(gfx)?;
        self.show_window();
        Ok(())
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn hide(&mut self) {
        self.drag = None;
        self.clear_password_prompt();
        // SAFETY: Releases capture if held and hides our own window.
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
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
            self.closed_view = Some(self.state.view);
        }
    }

    fn clear_password_prompt(&mut self) {
        self.state.wifi_password_target = None;
        self.state.wifi_password_input.clear();
        self.state.wifi_password_visible = false;
        self.state.wifi_connecting = false;
    }

    pub fn on_escape(&mut self, gfx: &Gfx) -> Result<()> {
        if self.state.wifi_password_target.is_some() {
            self.clear_password_prompt();
            self.state.wifi_status = None;
            self.resize_if_visible();
            self.render(gfx)?;
            return Ok(());
        }
        self.hide();
        Ok(())
    }

    pub fn on_char(&mut self, gfx: &Gfx, unit: u16) -> Result<()> {
        if self.state.view != PanelView::Wifi
            || self.state.wifi_password_target.is_none()
            || self.state.wifi_connecting
        {
            return Ok(());
        }
        match unit {
            0x08 => {
                // Backspace
                self.state.wifi_password_input.pop();
                self.render(gfx)?;
            }
            0x0D => {
                // Enter -> submit password
                self.submit_wifi_password(gfx)?;
            }
            0x16 => {
                // Ctrl+V -> paste clipboard
                if let Some(clip) = read_clipboard_text(self.hwnd) {
                    for ch in clip.chars() {
                        if !ch.is_control() && self.state.wifi_password_input.chars().count() < 63 {
                            self.state.wifi_password_input.push(ch);
                        }
                    }
                    self.render(gfx)?;
                }
            }
            0x1B => {
                // Escape (already handled in WM_KEYDOWN, ignore control char)
            }
            code if code >= 0x20 => {
                if let Some(ch) = char::from_u32(u32::from(code))
                    && !ch.is_control()
                    && self.state.wifi_password_input.chars().count() < 63
                {
                    self.state.wifi_password_input.push(ch);
                    self.render(gfx)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn read_fast_state(&mut self) {
        self.state.airplane_on = status::is_airplane_mode();
        self.state.night_light_on = night_light::is_enabled();
        self.state.power = power_mode::current().flatten();
        if let Some(v) = status::get_volume() {
            self.state.volume = v;
        }
        self.state.outputs = audio_devices::devices(AudioFlow::Output);
        self.state.inputs = audio_devices::devices(AudioFlow::Input);
        self.state.wifi_on = matches!(status::network(), status::Network::Wifi { .. });
    }

    fn spawn_async_read(&self) {
        let hwnd_raw = self.hwnd.0 as isize;
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("muelle-cc-read".into())
            .spawn(move || {
                let r = radios::read_states();
                let b = brightness::get();
                let nets = wifi::list_networks();
                let bt = bluetooth::list_devices();
                let _ = tx.send(AsyncUpdate {
                    radios: Some(r),
                    brightness: Some(b),
                    wifi_networks: Some(nets),
                    bt_devices: Some(bt),
                    wifi_status: None,
                    clear_password_prompt: false,
                    wifi_connecting: None,
                });
                notify_ui(hwnd_raw);
            });
    }

    fn spawn_wifi_refresh(&mut self, trigger_scan: bool) {
        self.state.wifi_loading = true;
        let hwnd_raw = self.hwnd.0 as isize;
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("muelle-cc-wifi".into())
            .spawn(move || {
                if trigger_scan {
                    wifi::trigger_scan();
                    std::thread::sleep(Duration::from_millis(600));
                }
                let r = radios::read_states();
                let nets = wifi::list_networks();
                let _ = tx.send(AsyncUpdate {
                    radios: Some(r),
                    brightness: None,
                    wifi_networks: Some(nets),
                    bt_devices: None,
                    wifi_status: Some(None),
                    clear_password_prompt: false,
                    wifi_connecting: Some(false),
                });
                notify_ui(hwnd_raw);
            });
    }

    fn spawn_bluetooth_refresh(&mut self) {
        self.state.bt_loading = true;
        let hwnd_raw = self.hwnd.0 as isize;
        let tx = self.tx.clone();
        let _ = std::thread::Builder::new()
            .name("muelle-cc-bt".into())
            .spawn(move || {
                let r = radios::read_states();
                let bt = bluetooth::list_devices();
                let _ = tx.send(AsyncUpdate {
                    radios: Some(r),
                    brightness: None,
                    wifi_networks: None,
                    bt_devices: Some(bt),
                    wifi_status: None,
                    clear_password_prompt: false,
                    wifi_connecting: None,
                });
                notify_ui(hwnd_raw);
            });
    }

    pub fn apply_async_state(
        &mut self,
        gfx: &Gfx,
        _radio_bits: usize,
        _bright_val: isize,
    ) -> Result<()> {
        let mut changed = false;
        while let Ok(upd) = self.rx.try_recv() {
            changed = true;
            if let Some(r) = upd.radios {
                if let Some(w) = r.wifi {
                    self.state.wifi_on = w;
                }
                if let Some(bt) = r.bluetooth {
                    self.state.bluetooth_on = bt;
                }
            }
            if let Some(b) = upd.brightness {
                self.state.brightness = b;
            }
            if let Some(nets) = upd.wifi_networks {
                self.state.wifi_networks = nets;
                self.state.wifi_loading = false;
            }
            if let Some(bt) = upd.bt_devices {
                self.state.bt_devices = bt;
                self.state.bt_loading = false;
            }
            if let Some(st) = upd.wifi_status {
                self.state.wifi_status = st;
            }
            if let Some(conn) = upd.wifi_connecting {
                self.state.wifi_connecting = conn;
            }
            if upd.clear_password_prompt {
                self.clear_password_prompt();
            }
        }
        self.state.airplane_on = status::is_airplane_mode();
        if changed && self.visible {
            self.resize_if_visible();
            self.render(gfx)?;
        }
        Ok(())
    }

    fn active_devices(&self) -> &[AudioDevice] {
        match self.state.tab {
            AudioTab::Output => &self.state.outputs,
            AudioTab::Input => &self.state.inputs,
        }
    }

    fn panel_height(&self) -> f32 {
        match self.state.view {
            PanelView::Main => {
                let rows = self.active_devices().len().clamp(1, MAX_AUDIO_ROWS) as f32;
                let audio_card_h = AUDIO_HEADER_H + rows * AUDIO_ROW_H + 10.0;
                let bright_h = if self.state.brightness.is_some() {
                    SLIDER_CARD_H + GAP
                } else {
                    0.0
                };
                PAD * 2.0
                    + TOP_ROW_H
                    + GAP
                    + POWER_CARD_H
                    + GAP
                    + bright_h
                    + SLIDER_CARD_H
                    + GAP
                    + audio_card_h
            }
            PanelView::Wifi => {
                let body_h = if !self.state.wifi_on {
                    52.0
                } else if self.state.wifi_password_target.is_some() {
                    let status_h = if self.state.wifi_status.is_some() {
                        22.0
                    } else {
                        0.0
                    };
                    PW_CARD_H + status_h
                } else {
                    let rows = self.state.wifi_networks.len().clamp(1, MAX_SUB_ROWS) as f32;
                    let status_h = if self.state.wifi_status.is_some() {
                        22.0
                    } else {
                        0.0
                    };
                    SUB_SECTION_H + status_h + rows * SUB_ROW_H + 12.0
                };
                PAD * 2.0 + SUB_HEADER_H + GAP + body_h + GAP + SUB_FOOTER_H
            }
            PanelView::Bluetooth => {
                let body_h = if !self.state.bluetooth_on {
                    52.0
                } else {
                    let rows = self.state.bt_devices.len().clamp(1, MAX_SUB_ROWS) as f32;
                    SUB_SECTION_H + rows * SUB_ROW_H + 12.0
                };
                PAD * 2.0 + SUB_HEADER_H + GAP + body_h + GAP + SUB_FOOTER_H
            }
        }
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
        // SAFETY: Resizes our own popup when content height changes.
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
        }
    }

    pub fn render(&mut self, gfx: &Gfx) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let width = px(PANEL_W);
        let height = px(self.panel_height());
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

        match self.state.view {
            PanelView::Main => self.render_main(look, gfx, &layers, &pal)?,
            PanelView::Wifi => self.render_wifi_subview(look, gfx, &layers, &pal)?,
            PanelView::Bluetooth => self.render_bluetooth_subview(look, gfx, &layers, &pal)?,
        }

        Ok(())
    }

    fn render_main(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let inner_w = PANEL_W - PAD * 2.0;
        let half_w = (inner_w - GAP) / 2.0;
        let mut cur_y = PAD;

        // --- Row 1 Left: Connectivity (Wi-Fi + Bluetooth) ---
        let wifi_sub = if !self.state.wifi_on {
            "Desactivado".to_owned()
        } else if let Some(net) = self.state.wifi_networks.iter().find(|n| n.connected) {
            net.ssid.clone()
        } else {
            "Activado".to_owned()
        };
        let bt_connected: Vec<&str> = self
            .state
            .bt_devices
            .iter()
            .filter(|d| d.connected)
            .map(|d| d.name.as_str())
            .collect();
        let bt_sub = if !self.state.bluetooth_on {
            "Desactivado".to_owned()
        } else if bt_connected.len() == 1 {
            bt_connected[0].to_owned()
        } else if bt_connected.len() > 1 {
            format!("{} conectados", bt_connected.len())
        } else {
            "Activado".to_owned()
        };

        let mini_h = (TOP_ROW_H - GAP) / 2.0;

        self.draw_connectivity_row(
            look,
            gfx,
            layers,
            pal,
            PAD,
            cur_y,
            half_w,
            mini_h,
            '\u{E701}',
            "Wi-Fi",
            &wifi_sub,
            self.state.wifi_on,
            pal.accent_blue,
            Action::ToggleWifi,
            Action::OpenWifiView,
        )?;
        self.draw_connectivity_row(
            look,
            gfx,
            layers,
            pal,
            PAD,
            cur_y + mini_h + GAP,
            half_w,
            mini_h,
            '\u{E702}',
            "Bluetooth",
            &bt_sub,
            self.state.bluetooth_on,
            pal.accent_blue,
            Action::ToggleBluetooth,
            Action::OpenBluetoothView,
        )?;

        // --- Row 1 Right: Airplane Mode + Night Light floating pills ---
        let right_x = PAD + half_w + GAP;
        self.draw_mini_toggle(
            look,
            gfx,
            layers,
            pal,
            right_x,
            cur_y,
            half_w,
            mini_h,
            '\u{E709}',
            "Modo avión",
            self.state.airplane_on,
            pal.accent_orange,
            Action::ToggleAirplane,
        )?;
        self.draw_mini_toggle(
            look,
            gfx,
            layers,
            pal,
            right_x,
            cur_y + mini_h + GAP,
            half_w,
            mini_h,
            '\u{E708}',
            "Luz nocturna",
            self.state.night_light_on,
            pal.accent_amber,
            Action::ToggleNightLight,
        )?;
        cur_y += TOP_ROW_H + GAP;

        // --- Row 2: Power Mode Floating Card ---
        add_floating_card(
            look,
            gfx,
            layers,
            px(PAD),
            px(cur_y),
            px(inner_w),
            px(POWER_CARD_H),
            px(CARD_R),
            s,
        )?;
        add_text(
            gfx,
            layers,
            "Energía",
            px(PAD + 12.0),
            px(cur_y + 7.0),
            px(inner_w - 24.0),
            s,
            11.0,
            true,
            pal.ink,
            0.78,
        )?;
        let seg_pad = 10.0;
        let seg_gap = 6.0;
        let seg_w = (inner_w - seg_pad * 2.0 - seg_gap * 2.0) / 3.0;
        let seg_y = cur_y + 26.0;
        let seg_h = 24.0;
        let modes = [
            (PowerMode::Efficiency, "Eficiencia"),
            (PowerMode::Balanced, "Equilibrado"),
            (PowerMode::Performance, "Rendimiento"),
        ];
        for (i, (mode, label)) in modes.into_iter().enumerate() {
            let sx = PAD + seg_pad + i as f32 * (seg_w + seg_gap);
            let active = self.state.power == Some(mode);
            let fill = if active {
                pal.accent_green
            } else {
                pal.pill_off
            };
            let ink = if active { Ink::Light } else { pal.ink };
            add_rounded_rect(
                gfx,
                layers,
                px(sx),
                px(seg_y),
                px(seg_w),
                px(seg_h),
                px(8.0),
                fill,
                None,
            )?;
            add_text(
                gfx,
                layers,
                label,
                px(sx + 8.0),
                px(seg_y + 4.5),
                px(seg_w - 16.0),
                s,
                10.5,
                active,
                ink,
                if active { 0.98 } else { 0.85 },
            )?;
            self.hits.push((
                HitRect {
                    x: px(sx),
                    y: px(seg_y),
                    w: px(seg_w),
                    h: px(seg_h),
                },
                Action::SetPower(mode),
            ));
        }
        cur_y += POWER_CARD_H + GAP;

        // --- Row 3: Brightness Slider ---
        if let Some(bright) = self.state.brightness {
            self.draw_slider_card(
                look, gfx, layers, pal, PAD, cur_y, inner_w, "Pantalla", '\u{E706}', bright, false,
                None, true,
            )?;
            cur_y += SLIDER_CARD_H + GAP;
        }

        // --- Row 4: Volume Slider ---
        let vol_glyph = if self.state.volume.muted {
            '\u{E74F}'
        } else {
            match self.state.volume.level {
                0 => '\u{E992}',
                1 => '\u{E993}',
                2 => '\u{E994}',
                _ => '\u{E995}',
            }
        };
        self.draw_slider_card(
            look,
            gfx,
            layers,
            pal,
            PAD,
            cur_y,
            inner_w,
            "Sonido",
            vol_glyph,
            self.state.volume.percent,
            self.state.volume.muted,
            Some(Action::ToggleMute),
            false,
        )?;
        cur_y += SLIDER_CARD_H + GAP;

        // --- Row 5: Audio Output / Input Device Picker ---
        let devices: Vec<AudioDevice> = self
            .active_devices()
            .iter()
            .take(MAX_AUDIO_ROWS)
            .cloned()
            .collect();
        let row_count = devices.len().max(1);
        let audio_h = AUDIO_HEADER_H + row_count as f32 * AUDIO_ROW_H + 10.0;
        add_floating_card(
            look,
            gfx,
            layers,
            px(PAD),
            px(cur_y),
            px(inner_w),
            px(audio_h),
            px(CARD_R),
            s,
        )?;
        let tab_w = (inner_w - 20.0 - 6.0) / 2.0;
        for (idx, (tab, title)) in [(AudioTab::Output, "Salida"), (AudioTab::Input, "Entrada")]
            .into_iter()
            .enumerate()
        {
            let tx = PAD + 10.0 + idx as f32 * (tab_w + 6.0);
            let ty = cur_y + 8.0;
            let active = self.state.tab == tab;
            add_rounded_rect(
                gfx,
                layers,
                px(tx),
                px(ty),
                px(tab_w),
                px(22.0),
                px(7.0),
                if active {
                    pal.accent_blue
                } else {
                    pal.pill_off
                },
                None,
            )?;
            add_text(
                gfx,
                layers,
                title,
                px(tx + 10.0),
                px(ty + 3.5),
                px(tab_w - 20.0),
                s,
                11.0,
                active,
                if active { Ink::Light } else { pal.ink },
                if active { 0.98 } else { 0.84 },
            )?;
            self.hits.push((
                HitRect {
                    x: px(tx),
                    y: px(ty),
                    w: px(tab_w),
                    h: px(22.0),
                },
                Action::SelectTab(tab),
            ));
        }

        let list_y = cur_y + AUDIO_HEADER_H + 2.0;
        if devices.is_empty() {
            add_text(
                gfx,
                layers,
                "Sin dispositivos disponibles",
                px(PAD + 12.0),
                px(list_y + 6.0),
                px(inner_w - 24.0),
                s,
                11.5,
                false,
                pal.ink,
                0.6,
            )?;
        } else {
            for (i, dev) in devices.iter().enumerate() {
                let ry = list_y + i as f32 * AUDIO_ROW_H;
                let rx = PAD + 8.0;
                let rw = inner_w - 16.0;
                if dev.default {
                    add_rounded_rect(
                        gfx,
                        layers,
                        px(rx),
                        px(ry + 1.0),
                        px(rw),
                        px(AUDIO_ROW_H - 2.0),
                        px(8.0),
                        pal.row_active,
                        None,
                    )?;
                    add_glyph(
                        gfx,
                        layers,
                        '\u{E73E}',
                        px(rx + 7.0),
                        px(ry + 6.0),
                        s * 0.85,
                        pal.ink,
                        0.96,
                    )?;
                }
                add_text(
                    gfx,
                    layers,
                    &dev.name,
                    px(rx + 28.0),
                    px(ry + 7.0),
                    px(rw - 36.0),
                    s,
                    11.5,
                    dev.default,
                    pal.ink,
                    if dev.default { 0.98 } else { 0.82 },
                )?;
                self.hits.push((
                    HitRect {
                        x: px(rx),
                        y: px(ry),
                        w: px(rw),
                        h: px(AUDIO_ROW_H),
                    },
                    Action::SelectDevice(dev.id.clone()),
                ));
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Draws a floating sub-panel header with back button, title, and toggle switch"
    )]
    fn draw_sub_header(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
        title: &str,
        is_on: bool,
        toggle_action: Action,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let inner_w = PANEL_W - PAD * 2.0;

        add_floating_card(
            look,
            gfx,
            layers,
            px(PAD),
            px(PAD),
            px(inner_w),
            px(SUB_HEADER_H),
            px(SUB_HEADER_H / 2.0),
            s,
        )?;

        let back_x = PAD + 6.0;
        let back_y = PAD + 6.0;
        add_rounded_rect(
            gfx,
            layers,
            px(back_x),
            px(back_y),
            px(28.0),
            px(28.0),
            px(14.0),
            pal.pill_off,
            None,
        )?;
        add_glyph(
            gfx,
            layers,
            '\u{E76B}',
            px(back_x + 7.5),
            px(back_y + 7.0),
            s * 0.78,
            pal.ink,
            0.92,
        )?;
        self.hits.push((
            HitRect {
                x: px(back_x),
                y: px(back_y),
                w: px(28.0),
                h: px(28.0),
            },
            Action::BackToMain,
        ));

        add_text(
            gfx,
            layers,
            title,
            px(PAD + 44.0),
            px(PAD + 11.0),
            px(inner_w - 110.0),
            s,
            13.0,
            true,
            pal.ink,
            0.96,
        )?;

        let sw_w = 42.0;
        let sw_h = 24.0;
        let sw_x = PAD + inner_w - sw_w - 10.0;
        let sw_y = PAD + (SUB_HEADER_H - sw_h) / 2.0;
        add_rounded_rect(
            gfx,
            layers,
            px(sw_x),
            px(sw_y),
            px(sw_w),
            px(sw_h),
            px(sw_h / 2.0),
            if is_on { pal.accent_blue } else { pal.pill_off },
            None,
        )?;
        let knob = 18.0;
        let kx = if is_on {
            sw_x + sw_w - knob - 3.0
        } else {
            sw_x + 3.0
        };
        add_rounded_rect(
            gfx,
            layers,
            px(kx),
            px(sw_y + 3.0),
            px(knob),
            px(knob),
            px(knob / 2.0),
            rgba(255, 255, 255, 245),
            None,
        )?;
        self.hits.push((
            HitRect {
                x: px(sw_x - 4.0),
                y: px(sw_y - 4.0),
                w: px(sw_w + 8.0),
                h: px(sw_h + 8.0),
            },
            toggle_action,
        ));
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Draws a floating sub-panel footer button linking to Windows Settings"
    )]
    fn draw_sub_footer(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
        y: f32,
        label: &str,
        action: Action,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let inner_w = PANEL_W - PAD * 2.0;
        add_floating_card(
            look,
            gfx,
            layers,
            px(PAD),
            px(y),
            px(inner_w),
            px(SUB_FOOTER_H),
            px(SUB_FOOTER_H / 2.0),
            s,
        )?;
        add_text(
            gfx,
            layers,
            label,
            px(PAD + 14.0),
            px(y + 9.0),
            px(inner_w - 44.0),
            s,
            11.5,
            false,
            pal.ink,
            0.88,
        )?;
        add_glyph(
            gfx,
            layers,
            '\u{E76C}',
            px(PAD + inner_w - 22.0),
            px(y + 10.0),
            s * 0.72,
            pal.ink,
            0.55,
        )?;
        self.hits.push((
            HitRect {
                x: px(PAD),
                y: px(y),
                w: px(inner_w),
                h: px(SUB_FOOTER_H),
            },
            action,
        ));
        Ok(())
    }

    fn render_wifi_subview(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let inner_w = PANEL_W - PAD * 2.0;

        self.draw_sub_header(
            look,
            gfx,
            layers,
            pal,
            "Wi-Fi",
            self.state.wifi_on,
            Action::ToggleWifi,
        )?;

        let mut cur_y = PAD + SUB_HEADER_H + GAP;
        if !self.state.wifi_on {
            let body_h = 52.0;
            add_floating_card(
                look,
                gfx,
                layers,
                px(PAD),
                px(cur_y),
                px(inner_w),
                px(body_h),
                px(CARD_R),
                s,
            )?;
            add_text(
                gfx,
                layers,
                "Wi-Fi desactivado",
                px(PAD + 14.0),
                px(cur_y + 17.0),
                px(inner_w - 28.0),
                s,
                12.0,
                false,
                pal.ink,
                0.65,
            )?;
            cur_y += body_h + GAP;
        } else if let Some(target) = self.state.wifi_password_target.clone() {
            // Inline password prompt card right inside the Wi-Fi modal.
            let status_h = if self.state.wifi_status.is_some() {
                22.0
            } else {
                0.0
            };
            let card_h = PW_CARD_H + status_h;
            add_floating_card(
                look,
                gfx,
                layers,
                px(PAD),
                px(cur_y),
                px(inner_w),
                px(card_h),
                px(CARD_R),
                s,
            )?;
            add_text(
                gfx,
                layers,
                &format!("Contraseña para «{}»", target.ssid),
                px(PAD + 12.0),
                px(cur_y + 12.0),
                px(inner_w - 24.0),
                s,
                12.0,
                true,
                pal.ink,
                0.95,
            )?;
            let mut field_y = cur_y + 36.0;
            if let Some(msg) = &self.state.wifi_status {
                add_text(
                    gfx,
                    layers,
                    msg,
                    px(PAD + 12.0),
                    px(field_y),
                    px(inner_w - 24.0),
                    s,
                    10.5,
                    false,
                    pal.ink,
                    0.78,
                )?;
                field_y += status_h;
            }
            // Input box with active blue border.
            let inp_x = PAD + 12.0;
            let inp_w = inner_w - 24.0;
            let inp_h = 32.0;
            add_rounded_rect(
                gfx,
                layers,
                px(inp_x),
                px(field_y),
                px(inp_w),
                px(inp_h),
                px(9.0),
                pal.input_fill,
                Some(pal.accent_blue),
            )?;
            let display = if self.state.wifi_password_input.is_empty() {
                "Escribe la contraseña…".to_owned()
            } else if self.state.wifi_password_visible {
                format!("{}|", self.state.wifi_password_input)
            } else {
                let dots = "•".repeat(self.state.wifi_password_input.chars().count());
                format!("{dots}|")
            };
            let is_placeholder = self.state.wifi_password_input.is_empty();
            add_text(
                gfx,
                layers,
                &display,
                px(inp_x + 10.0),
                px(field_y + 7.5),
                px(inp_w - 44.0),
                s,
                12.0,
                false,
                pal.ink,
                if is_placeholder { 0.45 } else { 0.96 },
            )?;
            // Eye icon to toggle password visibility.
            let eye_x = inp_x + inp_w - 28.0;
            let eye_y = field_y + 4.0;
            add_glyph(
                gfx,
                layers,
                if self.state.wifi_password_visible {
                    '\u{ED1A}'
                } else {
                    '\u{E7B3}'
                },
                px(eye_x + 3.0),
                px(eye_y + 4.0),
                s * 0.85,
                pal.ink,
                0.76,
            )?;
            self.hits.push((
                HitRect {
                    x: px(eye_x - 2.0),
                    y: px(field_y),
                    w: px(30.0),
                    h: px(inp_h),
                },
                Action::TogglePasswordMask,
            ));

            // Buttons row: Cancelar / Conectar.
            let btn_y = field_y + inp_h + 12.0;
            let btn_h = 28.0;
            let btn_gap = 8.0;
            let btn_w = (inp_w - btn_gap) / 2.0;

            add_rounded_rect(
                gfx,
                layers,
                px(inp_x),
                px(btn_y),
                px(btn_w),
                px(btn_h),
                px(9.0),
                pal.pill_off,
                None,
            )?;
            add_text(
                gfx,
                layers,
                "Cancelar",
                px(inp_x + 42.0),
                px(btn_y + 6.0),
                px(btn_w - 20.0),
                s,
                11.5,
                false,
                pal.ink,
                0.9,
            )?;
            self.hits.push((
                HitRect {
                    x: px(inp_x),
                    y: px(btn_y),
                    w: px(btn_w),
                    h: px(btn_h),
                },
                Action::CancelWifiPassword,
            ));

            let can_connect =
                !self.state.wifi_connecting && self.state.wifi_password_input.chars().count() >= 8;
            let con_x = inp_x + btn_w + btn_gap;
            add_rounded_rect(
                gfx,
                layers,
                px(con_x),
                px(btn_y),
                px(btn_w),
                px(btn_h),
                px(9.0),
                if can_connect {
                    pal.accent_blue
                } else {
                    pal.pill_off
                },
                None,
            )?;
            add_text(
                gfx,
                layers,
                if self.state.wifi_connecting {
                    "Conectando…"
                } else {
                    "Conectar"
                },
                px(con_x + 38.0),
                px(btn_y + 6.0),
                px(btn_w - 20.0),
                s,
                11.5,
                true,
                if can_connect { Ink::Light } else { pal.ink },
                if can_connect { 0.98 } else { 0.55 },
            )?;
            if can_connect {
                self.hits.push((
                    HitRect {
                        x: px(con_x),
                        y: px(btn_y),
                        w: px(btn_w),
                        h: px(btn_h),
                    },
                    Action::SubmitWifiPassword,
                ));
            }
            cur_y += card_h + GAP;
        } else {
            let nets: Vec<WifiNetwork> = self
                .state
                .wifi_networks
                .iter()
                .take(MAX_SUB_ROWS)
                .cloned()
                .collect();
            let rows = nets.len().max(1);
            let status_h = if self.state.wifi_status.is_some() {
                22.0
            } else {
                0.0
            };
            let body_h = SUB_SECTION_H + status_h + rows as f32 * SUB_ROW_H + 12.0;
            add_floating_card(
                look,
                gfx,
                layers,
                px(PAD),
                px(cur_y),
                px(inner_w),
                px(body_h),
                px(CARD_R),
                s,
            )?;

            add_text(
                gfx,
                layers,
                if self.state.wifi_loading {
                    "Buscando redes…"
                } else {
                    "Redes disponibles"
                },
                px(PAD + 12.0),
                px(cur_y + 7.0),
                px(inner_w - 92.0),
                s,
                11.0,
                true,
                pal.ink,
                0.75,
            )?;
            let ref_w = 66.0;
            let ref_x = PAD + inner_w - ref_w - 10.0;
            let ref_y = cur_y + 4.0;
            add_rounded_rect(
                gfx,
                layers,
                px(ref_x),
                px(ref_y),
                px(ref_w),
                px(20.0),
                px(7.0),
                pal.pill_off,
                None,
            )?;
            add_text(
                gfx,
                layers,
                "Buscar",
                px(ref_x + 12.0),
                px(ref_y + 3.0),
                px(ref_w - 20.0),
                s,
                10.5,
                false,
                pal.ink,
                0.86,
            )?;
            self.hits.push((
                HitRect {
                    x: px(ref_x),
                    y: px(ref_y),
                    w: px(ref_w),
                    h: px(20.0),
                },
                Action::ScanWifi,
            ));

            let mut list_y = cur_y + SUB_SECTION_H + 4.0;
            if let Some(msg) = &self.state.wifi_status {
                add_text(
                    gfx,
                    layers,
                    msg,
                    px(PAD + 12.0),
                    px(list_y),
                    px(inner_w - 24.0),
                    s,
                    10.5,
                    false,
                    pal.ink,
                    0.72,
                )?;
                list_y += status_h;
            }

            if nets.is_empty() {
                add_text(
                    gfx,
                    layers,
                    "No se encontraron redes Wi-Fi",
                    px(PAD + 12.0),
                    px(list_y + 8.0),
                    px(inner_w - 24.0),
                    s,
                    11.5,
                    false,
                    pal.ink,
                    0.62,
                )?;
            } else {
                for (i, net) in nets.iter().enumerate() {
                    let ry = list_y + i as f32 * SUB_ROW_H;
                    let rx = PAD + 8.0;
                    let rw = inner_w - 16.0;
                    if net.connected {
                        add_rounded_rect(
                            gfx,
                            layers,
                            px(rx),
                            px(ry + 1.0),
                            px(rw),
                            px(SUB_ROW_H - 2.0),
                            px(10.0),
                            pal.row_active,
                            None,
                        )?;
                    }
                    let circ = 26.0;
                    let cx = rx + 6.0;
                    let cy = ry + (SUB_ROW_H - circ) / 2.0;
                    add_rounded_rect(
                        gfx,
                        layers,
                        px(cx),
                        px(cy),
                        px(circ),
                        px(circ),
                        px(circ / 2.0),
                        if net.connected {
                            pal.accent_blue
                        } else {
                            pal.pill_off
                        },
                        None,
                    )?;
                    add_glyph(
                        gfx,
                        layers,
                        wifi_signal_glyph(net.signal),
                        px(cx + 5.5),
                        px(cy + 5.5),
                        s * 0.82,
                        if net.connected { Ink::Light } else { pal.ink },
                        0.95,
                    )?;

                    let tag = if net.connected {
                        "Conectado"
                    } else if !net.profile_name.is_empty() {
                        "Guardada"
                    } else if !net.secured {
                        "Abierta"
                    } else {
                        ""
                    };
                    let right_reserve = if net.secured { 92.0 } else { 74.0 };
                    add_text(
                        gfx,
                        layers,
                        &net.ssid,
                        px(cx + circ + 9.0),
                        px(ry + 9.5),
                        px(rw - circ - right_reserve),
                        s,
                        11.5,
                        net.connected,
                        pal.ink,
                        if net.connected { 0.98 } else { 0.88 },
                    )?;
                    if !tag.is_empty() {
                        add_text(
                            gfx,
                            layers,
                            tag,
                            px(rx + rw - if net.secured { 80.0 } else { 64.0 }),
                            px(ry + 10.5),
                            px(58.0),
                            s,
                            10.0,
                            false,
                            pal.ink,
                            0.62,
                        )?;
                    }
                    if net.secured {
                        add_glyph(
                            gfx,
                            layers,
                            '\u{E72E}',
                            px(rx + rw - 20.0),
                            px(ry + 10.5),
                            s * 0.72,
                            pal.ink,
                            0.62,
                        )?;
                    }
                    let act = if net.connected {
                        Action::DisconnectWifi
                    } else {
                        Action::ConnectWifi(i)
                    };
                    self.hits.push((
                        HitRect {
                            x: px(rx),
                            y: px(ry),
                            w: px(rw),
                            h: px(SUB_ROW_H),
                        },
                        act,
                    ));
                }
            }
            cur_y += body_h + GAP;
        }

        self.draw_sub_footer(
            look,
            gfx,
            layers,
            pal,
            cur_y,
            "Configuración de Wi-Fi…",
            Action::OpenWifiSettings,
        )?;
        Ok(())
    }

    fn render_bluetooth_subview(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        let inner_w = PANEL_W - PAD * 2.0;

        self.draw_sub_header(
            look,
            gfx,
            layers,
            pal,
            "Bluetooth",
            self.state.bluetooth_on,
            Action::ToggleBluetooth,
        )?;

        let mut cur_y = PAD + SUB_HEADER_H + GAP;
        if !self.state.bluetooth_on {
            let body_h = 52.0;
            add_floating_card(
                look,
                gfx,
                layers,
                px(PAD),
                px(cur_y),
                px(inner_w),
                px(body_h),
                px(CARD_R),
                s,
            )?;
            add_text(
                gfx,
                layers,
                "Bluetooth desactivado",
                px(PAD + 14.0),
                px(cur_y + 17.0),
                px(inner_w - 28.0),
                s,
                12.0,
                false,
                pal.ink,
                0.65,
            )?;
            cur_y += body_h + GAP;
        } else {
            let devs: Vec<BluetoothDevice> = self
                .state
                .bt_devices
                .iter()
                .take(MAX_SUB_ROWS)
                .cloned()
                .collect();
            let rows = devs.len().max(1);
            let body_h = SUB_SECTION_H + rows as f32 * SUB_ROW_H + 12.0;
            add_floating_card(
                look,
                gfx,
                layers,
                px(PAD),
                px(cur_y),
                px(inner_w),
                px(body_h),
                px(CARD_R),
                s,
            )?;

            add_text(
                gfx,
                layers,
                if self.state.bt_loading {
                    "Actualizando…"
                } else {
                    "Dispositivos"
                },
                px(PAD + 12.0),
                px(cur_y + 7.0),
                px(inner_w - 102.0),
                s,
                11.0,
                true,
                pal.ink,
                0.75,
            )?;
            let ref_w = 76.0;
            let ref_x = PAD + inner_w - ref_w - 10.0;
            let ref_y = cur_y + 4.0;
            add_rounded_rect(
                gfx,
                layers,
                px(ref_x),
                px(ref_y),
                px(ref_w),
                px(20.0),
                px(7.0),
                pal.pill_off,
                None,
            )?;
            add_text(
                gfx,
                layers,
                "Actualizar",
                px(ref_x + 10.0),
                px(ref_y + 3.0),
                px(ref_w - 16.0),
                s,
                10.5,
                false,
                pal.ink,
                0.86,
            )?;
            self.hits.push((
                HitRect {
                    x: px(ref_x),
                    y: px(ref_y),
                    w: px(ref_w),
                    h: px(20.0),
                },
                Action::RefreshBluetooth,
            ));

            let list_y = cur_y + SUB_SECTION_H + 4.0;
            if devs.is_empty() {
                add_text(
                    gfx,
                    layers,
                    "Sin dispositivos vinculados",
                    px(PAD + 12.0),
                    px(list_y + 8.0),
                    px(inner_w - 24.0),
                    s,
                    11.5,
                    false,
                    pal.ink,
                    0.62,
                )?;
            } else {
                for (i, dev) in devs.iter().enumerate() {
                    let ry = list_y + i as f32 * SUB_ROW_H;
                    let rx = PAD + 8.0;
                    let rw = inner_w - 16.0;
                    if dev.connected {
                        add_rounded_rect(
                            gfx,
                            layers,
                            px(rx),
                            px(ry + 1.0),
                            px(rw),
                            px(SUB_ROW_H - 2.0),
                            px(10.0),
                            pal.row_active,
                            None,
                        )?;
                    }
                    let circ = 26.0;
                    let cx = rx + 6.0;
                    let cy = ry + (SUB_ROW_H - circ) / 2.0;
                    add_rounded_rect(
                        gfx,
                        layers,
                        px(cx),
                        px(cy),
                        px(circ),
                        px(circ),
                        px(circ / 2.0),
                        if dev.connected {
                            pal.accent_blue
                        } else {
                            pal.pill_off
                        },
                        None,
                    )?;
                    add_glyph(
                        gfx,
                        layers,
                        dev.icon_glyph(),
                        px(cx + 5.5),
                        px(cy + 5.5),
                        s * 0.82,
                        if dev.connected { Ink::Light } else { pal.ink },
                        0.95,
                    )?;
                    add_text(
                        gfx,
                        layers,
                        &dev.name,
                        px(cx + circ + 9.0),
                        px(ry + 9.5),
                        px(rw - circ - 86.0),
                        s,
                        11.5,
                        dev.connected,
                        pal.ink,
                        if dev.connected { 0.98 } else { 0.88 },
                    )?;
                    add_text(
                        gfx,
                        layers,
                        if dev.connected {
                            "Conectado"
                        } else {
                            "Vinculado"
                        },
                        px(rx + rw - 68.0),
                        px(ry + 10.5),
                        px(62.0),
                        s,
                        10.0,
                        false,
                        pal.ink,
                        if dev.connected { 0.86 } else { 0.56 },
                    )?;
                    self.hits.push((
                        HitRect {
                            x: px(rx),
                            y: px(ry),
                            w: px(rw),
                            h: px(SUB_ROW_H),
                        },
                        Action::OpenBluetoothSettings,
                    ));
                }
            }
            cur_y += body_h + GAP;
        }

        self.draw_sub_footer(
            look,
            gfx,
            layers,
            pal,
            cur_y,
            "Configuración de Bluetooth…",
            Action::OpenBluetoothSettings,
        )?;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Draws a floating connectivity pill with toggle circle, status text, and sub-panel chevron"
    )]
    fn draw_connectivity_row(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        glyph: char,
        title: &str,
        subtitle: &str,
        active: bool,
        accent: Color,
        toggle_action: Action,
        open_view_action: Action,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        add_floating_card(
            look,
            gfx,
            layers,
            px(x),
            px(y),
            px(w),
            px(h),
            px(h / 2.0),
            s,
        )?;
        let circle = 34.0;
        let cx = x + 10.0;
        let cy = y + (h - circle) / 2.0;
        add_rounded_rect(
            gfx,
            layers,
            px(cx),
            px(cy),
            px(circle),
            px(circle),
            px(circle / 2.0),
            if active { accent } else { pal.pill_off },
            None,
        )?;
        add_glyph(
            gfx,
            layers,
            glyph,
            px(cx + 8.0),
            px(cy + 8.0),
            s * 0.95,
            if active { Ink::Light } else { pal.ink },
            0.95,
        )?;
        add_text(
            gfx,
            layers,
            title,
            px(cx + circle + 9.0),
            px(cy + 2.0),
            px(w - circle - 42.0),
            s,
            12.0,
            true,
            pal.ink,
            0.95,
        )?;
        add_text(
            gfx,
            layers,
            subtitle,
            px(cx + circle + 9.0),
            px(cy + 18.0),
            px(w - circle - 42.0),
            s,
            10.5,
            false,
            pal.ink,
            0.66,
        )?;
        let chev_x = x + w - 22.0;
        add_glyph(
            gfx,
            layers,
            '\u{E76C}',
            px(chev_x),
            px(cy + 10.0),
            s * 0.72,
            pal.ink,
            0.6,
        )?;
        self.hits.push((
            HitRect {
                x: px(cx - 2.0),
                y: px(y),
                w: px(circle + 6.0),
                h: px(h),
            },
            toggle_action,
        ));
        self.hits.push((
            HitRect {
                x: px(cx + circle + 4.0),
                y: px(y),
                w: px(w - circle - 14.0),
                h: px(h),
            },
            open_view_action,
        ));
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Draws a compact floating toggle pill for Airplane Mode and Night Light"
    )]
    fn draw_mini_toggle(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        glyph: char,
        label: &str,
        active: bool,
        accent: Color,
        action: Action,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        add_floating_card(
            look,
            gfx,
            layers,
            px(x),
            px(y),
            px(w),
            px(h),
            px(h / 2.0),
            s,
        )?;
        let circle = 30.0;
        let cx = x + 10.0;
        let cy = y + (h - circle) / 2.0;
        add_rounded_rect(
            gfx,
            layers,
            px(cx),
            px(cy),
            px(circle),
            px(circle),
            px(circle / 2.0),
            if active { accent } else { pal.pill_off },
            None,
        )?;
        add_glyph(
            gfx,
            layers,
            glyph,
            px(cx + 6.5),
            px(cy + 6.5),
            s * 0.9,
            if active { Ink::Light } else { pal.ink },
            0.95,
        )?;
        add_text(
            gfx,
            layers,
            label,
            px(cx + circle + 8.0),
            px(y + (h - 16.0) / 2.0),
            px(w - circle - 24.0),
            s,
            11.5,
            true,
            pal.ink,
            0.94,
        )?;
        self.hits.push((
            HitRect {
                x: px(x),
                y: px(y),
                w: px(w),
                h: px(h),
            },
            action,
        ));
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Draws a macOS-style floating capsule slider card for Brightness or Volume"
    )]
    fn draw_slider_card(
        &mut self,
        look: appearance::Look,
        gfx: &Gfx,
        layers: &VisualCollection,
        pal: &Palette,
        x: f32,
        y: f32,
        w: f32,
        title: &str,
        glyph: char,
        percent: u8,
        muted: bool,
        icon_action: Option<Action>,
        is_brightness: bool,
    ) -> Result<()> {
        let s = self.scale;
        let px = |v: f32| (v * s).round();
        add_floating_card(
            look,
            gfx,
            layers,
            px(x),
            px(y),
            px(w),
            px(SLIDER_CARD_H),
            px(CARD_R),
            s,
        )?;
        add_text(
            gfx,
            layers,
            title,
            px(x + 12.0),
            px(y + 7.0),
            px(w - 64.0),
            s,
            11.0,
            true,
            pal.ink,
            0.8,
        )?;
        let pct_text = if muted {
            "Silencio".to_owned()
        } else {
            format!("{percent}%")
        };
        add_text(
            gfx,
            layers,
            &pct_text,
            px(x + w - 58.0),
            px(y + 7.0),
            px(46.0),
            s,
            11.0,
            false,
            pal.ink,
            0.68,
        )?;

        let track_x = x + 12.0;
        let track_y = y + 28.0;
        let track_w = w - 24.0;
        let track_h = 24.0;
        add_rounded_rect(
            gfx,
            layers,
            px(track_x),
            px(track_y),
            px(track_w),
            px(track_h),
            px(track_h / 2.0),
            pal.trough,
            None,
        )?;
        let ratio = if muted {
            0.0
        } else {
            f32::from(percent.min(100)) / 100.0
        };
        let fill_w = (track_w * ratio).max(track_h);
        if ratio > 0.0 {
            add_rounded_rect(
                gfx,
                layers,
                px(track_x),
                px(track_y),
                px(fill_w.min(track_w)),
                px(track_h),
                px(track_h / 2.0),
                pal.slider_fill,
                None,
            )?;
        }
        let icon_ink = if ratio > 0.0 { Ink::Dark } else { pal.ink };
        add_glyph(
            gfx,
            layers,
            glyph,
            px(track_x + 4.0),
            px(track_y + 3.5),
            s * 0.92,
            icon_ink,
            0.86,
        )?;

        let track_hit = HitRect {
            x: px(track_x),
            y: px(track_y),
            w: px(track_w),
            h: px(track_h),
        };
        if let Some(action) = icon_action {
            let icon_hit = HitRect {
                x: px(track_x),
                y: px(track_y),
                w: px(track_h + 2.0),
                h: px(track_h),
            };
            self.hits.push((icon_hit, action));
            let slider_hit = HitRect {
                x: px(track_x + track_h + 2.0),
                y: px(track_y),
                w: px(track_w - track_h - 2.0),
                h: px(track_h),
            };
            self.hits
                .push((slider_hit, Action::VolumeSlider(track_hit)));
        } else if is_brightness {
            self.hits
                .push((track_hit, Action::BrightnessSlider(track_hit)));
        } else {
            self.hits.push((track_hit, Action::VolumeSlider(track_hit)));
        }
        Ok(())
    }

    fn submit_wifi_password(&mut self, gfx: &Gfx) -> Result<()> {
        let Some(net) = self.state.wifi_password_target.clone() else {
            return Ok(());
        };
        if self.state.wifi_connecting || self.state.wifi_password_input.chars().count() < 8 {
            return Ok(());
        }
        let password = self.state.wifi_password_input.clone();
        self.state.wifi_connecting = true;
        self.state.wifi_status = Some(format!("Conectando a {}…", net.ssid));
        self.resize_if_visible();
        self.render(gfx)?;
        let hwnd_raw = self.hwnd.0 as isize;
        let tx = self.tx.clone();
        let _ = std::thread::spawn(move || {
            let res = wifi::connect_with_password(&net, &password);
            let nets = wifi::list_networks();
            let (clear_prompt, status) = match res {
                ConnectResult::Connected => (true, None),
                ConnectResult::NeedsEnterpriseSettings => (
                    true,
                    Some("Red empresarial: ábrela desde Configuración.".to_owned()),
                ),
                ConnectResult::NeedsPassword | ConnectResult::Failed => (
                    false,
                    Some("No se pudo conectar. Verifica la contraseña.".to_owned()),
                ),
            };
            let _ = tx.send(AsyncUpdate {
                radios: Some(radios::read_states()),
                brightness: None,
                wifi_networks: Some(nets),
                bt_devices: None,
                wifi_status: Some(status),
                clear_password_prompt: clear_prompt,
                wifi_connecting: Some(false),
            });
            notify_ui(hwnd_raw);
        });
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
            Action::BackToMain => {
                self.state.view = PanelView::Main;
                self.clear_password_prompt();
                self.state.wifi_status = None;
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::OpenWifiView => {
                self.state.view = PanelView::Wifi;
                self.clear_password_prompt();
                self.state.wifi_status = None;
                self.spawn_wifi_refresh(false);
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::ScanWifi => {
                self.state.wifi_status = None;
                self.spawn_wifi_refresh(true);
                self.render(gfx)?;
            }
            Action::ConnectWifi(idx) => {
                if let Some(net) = self.state.wifi_networks.get(idx).cloned() {
                    // Unsaved secured personal network -> ask for password inline right here!
                    if net.profile_name.is_empty() && net.secured {
                        if net.auth == WifiAuth::Enterprise {
                            self.hide();
                            radios::open_settings_uri("ms-settings:network-wifi");
                            return Ok(());
                        }
                        self.state.wifi_password_target = Some(net);
                        self.state.wifi_password_input.clear();
                        self.state.wifi_password_visible = false;
                        self.state.wifi_connecting = false;
                        self.state.wifi_status = None;
                        self.resize_if_visible();
                        self.render(gfx)?;
                        return Ok(());
                    }
                    // Saved or open network -> connect directly in place.
                    self.state.wifi_status = Some(format!("Conectando a {}…", net.ssid));
                    self.resize_if_visible();
                    self.render(gfx)?;
                    let hwnd_raw = self.hwnd.0 as isize;
                    let tx = self.tx.clone();
                    let _ = std::thread::spawn(move || {
                        let res = wifi::connect(&net);
                        let nets = wifi::list_networks();
                        let status = match res {
                            ConnectResult::Connected => None,
                            ConnectResult::NeedsEnterpriseSettings => {
                                Some("Red empresarial: usa Configuración de Wi-Fi.".to_owned())
                            }
                            ConnectResult::NeedsPassword | ConnectResult::Failed => {
                                Some("No se pudo conectar a la red.".to_owned())
                            }
                        };
                        let _ = tx.send(AsyncUpdate {
                            radios: Some(radios::read_states()),
                            brightness: None,
                            wifi_networks: Some(nets),
                            bt_devices: None,
                            wifi_status: Some(status),
                            clear_password_prompt: false,
                            wifi_connecting: Some(false),
                        });
                        notify_ui(hwnd_raw);
                    });
                }
            }
            Action::TogglePasswordMask => {
                self.state.wifi_password_visible = !self.state.wifi_password_visible;
                self.render(gfx)?;
            }
            Action::SubmitWifiPassword => {
                self.submit_wifi_password(gfx)?;
            }
            Action::CancelWifiPassword => {
                self.clear_password_prompt();
                self.state.wifi_status = None;
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::DisconnectWifi => {
                self.state.wifi_status = Some("Desconectando…".to_owned());
                self.resize_if_visible();
                self.render(gfx)?;
                let hwnd_raw = self.hwnd.0 as isize;
                let tx = self.tx.clone();
                let _ = std::thread::spawn(move || {
                    let _ = wifi::disconnect();
                    std::thread::sleep(Duration::from_millis(450));
                    let _ = tx.send(AsyncUpdate {
                        radios: Some(radios::read_states()),
                        brightness: None,
                        wifi_networks: Some(wifi::list_networks()),
                        bt_devices: None,
                        wifi_status: Some(None),
                        clear_password_prompt: false,
                        wifi_connecting: Some(false),
                    });
                    notify_ui(hwnd_raw);
                });
            }
            Action::ToggleWifi => {
                let target = !self.state.wifi_on;
                self.state.wifi_on = target;
                self.clear_password_prompt();
                self.resize_if_visible();
                self.render(gfx)?;
                let hwnd_raw = self.hwnd.0 as isize;
                let tx = self.tx.clone();
                let _ = std::thread::spawn(move || {
                    let _ = radios::set_wifi(target);
                    std::thread::sleep(Duration::from_millis(350));
                    let _ = tx.send(AsyncUpdate {
                        radios: Some(radios::read_states()),
                        brightness: None,
                        wifi_networks: Some(if target {
                            wifi::list_networks()
                        } else {
                            Vec::new()
                        }),
                        bt_devices: None,
                        wifi_status: Some(None),
                        clear_password_prompt: false,
                        wifi_connecting: Some(false),
                    });
                    notify_ui(hwnd_raw);
                });
            }
            Action::OpenWifiSettings => {
                self.hide();
                radios::open_settings_uri("ms-settings:network-wifi");
            }
            Action::OpenBluetoothView => {
                self.state.view = PanelView::Bluetooth;
                self.spawn_bluetooth_refresh();
                self.resize_if_visible();
                self.render(gfx)?;
            }
            Action::RefreshBluetooth => {
                self.spawn_bluetooth_refresh();
                self.render(gfx)?;
            }
            Action::ToggleBluetooth => {
                let target = !self.state.bluetooth_on;
                self.state.bluetooth_on = target;
                self.resize_if_visible();
                self.render(gfx)?;
                let hwnd_raw = self.hwnd.0 as isize;
                let tx = self.tx.clone();
                let _ = std::thread::spawn(move || {
                    let _ = radios::set_bluetooth(target);
                    std::thread::sleep(Duration::from_millis(350));
                    let _ = tx.send(AsyncUpdate {
                        radios: Some(radios::read_states()),
                        brightness: None,
                        wifi_networks: None,
                        bt_devices: Some(if target {
                            bluetooth::list_devices()
                        } else {
                            Vec::new()
                        }),
                        wifi_status: None,
                        clear_password_prompt: false,
                        wifi_connecting: None,
                    });
                    notify_ui(hwnd_raw);
                });
            }
            Action::OpenBluetoothSettings => {
                self.hide();
                radios::open_settings_uri("ms-settings:bluetooth");
            }
            Action::ToggleAirplane => {
                if self.state.airplane_on {
                    self.hide();
                    radios::open_settings_uri("ms-settings:network-airplanemode");
                } else {
                    let turn_off = self.state.wifi_on || self.state.bluetooth_on;
                    let target = !turn_off;
                    self.state.wifi_on = target;
                    self.state.bluetooth_on = target;
                    self.render(gfx)?;
                    let hwnd_raw = self.hwnd.0 as isize;
                    let tx = self.tx.clone();
                    let _ = std::thread::spawn(move || {
                        let _ = radios::set_wifi(target);
                        let _ = radios::set_bluetooth(target);
                        let _ = tx.send(AsyncUpdate {
                            radios: Some(radios::read_states()),
                            brightness: None,
                            wifi_networks: Some(if target {
                                wifi::list_networks()
                            } else {
                                Vec::new()
                            }),
                            bt_devices: Some(if target {
                                bluetooth::list_devices()
                            } else {
                                Vec::new()
                            }),
                            wifi_status: None,
                            clear_password_prompt: false,
                            wifi_connecting: None,
                        });
                        notify_ui(hwnd_raw);
                    });
                }
            }
            Action::ToggleNightLight => {
                if let Some(now_on) = night_light::toggle() {
                    self.state.night_light_on = now_on;
                    self.render(gfx)?;
                } else {
                    self.hide();
                    radios::open_settings_uri("ms-settings:nightlight");
                }
            }
            Action::SetPower(mode) => {
                if power_mode::set(mode) {
                    self.state.power = Some(mode);
                    self.render(gfx)?;
                }
            }
            Action::ToggleMute => {
                if let Some(v) = status::toggle_mute_default() {
                    self.state.volume = v;
                    self.render(gfx)?;
                }
            }
            Action::BrightnessSlider(track) => {
                self.drag = Some((DragTarget::Brightness, track));
                // SAFETY: Captures mouse on our own window while dragging.
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.apply_slider_drag(gfx, DragTarget::Brightness, track, x, true)?;
            }
            Action::VolumeSlider(track) => {
                self.drag = Some((DragTarget::Volume, track));
                // SAFETY: Captures mouse on our own window while dragging.
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.apply_slider_drag(gfx, DragTarget::Volume, track, x, true)?;
            }
            Action::SelectTab(tab) => {
                if self.state.tab != tab {
                    self.state.tab = tab;
                    self.state.outputs = audio_devices::devices(AudioFlow::Output);
                    self.state.inputs = audio_devices::devices(AudioFlow::Input);
                    self.resize_if_visible();
                    self.render(gfx)?;
                }
            }
            Action::SelectDevice(id) => {
                let _ = audio_devices::set_default(&id);
                self.state.outputs = audio_devices::devices(AudioFlow::Output);
                self.state.inputs = audio_devices::devices(AudioFlow::Input);
                if let Some(v) = status::get_volume() {
                    self.state.volume = v;
                }
                self.render(gfx)?;
            }
        }
        Ok(())
    }

    pub fn on_move(&mut self, gfx: &Gfx, x: f32, _y: f32) -> Result<()> {
        if let Some((target, track)) = self.drag {
            self.apply_slider_drag(gfx, target, track, x, false)?;
        }
        Ok(())
    }

    pub fn on_release(&mut self) {
        if let Some((DragTarget::Brightness, _)) = self.drag.take()
            && let Some(pct) = self.state.brightness
        {
            let _ = std::thread::spawn(move || {
                let _ = brightness::set(pct);
            });
        }
        // SAFETY: Releases capture if our window still holds it.
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
    }

    fn apply_slider_drag(
        &mut self,
        gfx: &Gfx,
        target: DragTarget,
        track: HitRect,
        x: f32,
        force: bool,
    ) -> Result<()> {
        let ratio = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
        let pct = (ratio * 100.0).round() as u8;
        match target {
            DragTarget::Brightness => {
                if self.state.brightness == Some(pct) && !force {
                    return Ok(());
                }
                self.state.brightness = Some(pct);
                self.render(gfx)?;
                let should_send = force
                    || self
                        .last_brightness_sent
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(50));
                if should_send {
                    self.last_brightness_sent = Some(Instant::now());
                    let _ = std::thread::spawn(move || {
                        let _ = brightness::set(pct);
                    });
                }
            }
            DragTarget::Volume => {
                if self.state.volume.percent == pct && !self.state.volume.muted && !force {
                    return Ok(());
                }
                if let Some(v) = status::set_volume_percent(pct) {
                    self.state.volume = v;
                    self.render(gfx)?;
                }
            }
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

impl Drop for ControlCenter {
    fn drop(&mut self) {
        self.hide();
        // SAFETY: Destroys the popup window created in `ControlCenter::new`.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
