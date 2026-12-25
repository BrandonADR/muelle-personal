//! The window's picture on the Windows compositor, which can round its corners
//! further than Windows rounds a window, with the blurred desktop behind.

use std::cell::Cell;

use muelle_config::{Glass, Material};
use windows::Foundation::{IClosable, Size, TimeSpan};
use windows::Graphics::DirectX::{DirectXAlphaMode, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::UI::Color;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionColorSpace, CompositionDrawingSurface, CompositionRoundedRectangleGeometry,
    CompositionSpriteShape, Compositor, ContainerVisual, ShapeVisual, SpriteVisual,
};
use windows::Win32::Foundation::{HMODULE, HWND, POINT};
use windows::Win32::Graphics::Direct2D::{
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateDevice, ID2D1DeviceContext, ID2D1RenderTarget,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Composition::{
    ICompositionDrawingSurfaceInterop, ICompositorDesktopInterop, ICompositorInterop,
};
use windows::core::{Interface, Result, h};
use windows_numerics::{Matrix3x2, Vector2, Vector3};

/// How long the launcher takes to come and go, in milliseconds.
pub const APPEAR_MS: u32 = 220;
pub const LEAVE_MS: u32 = 150;
/// How much larger the launcher is when it starts to appear.
const ZOOM: f32 = 1.07;
/// How long one of the launcher's pages takes to slide into place.
const SLIDE_MS: u32 = 560;
/// A held app sinks to this size, then springs up past `LIFTED`.
const PRESSED: f32 = 0.88;
const SPRUNG: f32 = 1.13;
const LIFTED: f32 = 1.09;
const POP_MS: u32 = 340;

/// Compositor-level floating glass surface parameters matching
/// `Theme::floating_panel` in the dock (`apps/dock/src/scene.rs`).
#[derive(Clone, Copy, PartialEq)]
pub struct PanelMaterial {
    /// Whether this frame draws a floating glass panel (Start Menu panel or
    /// Spotlight window). False for full-screen Launchpad mode.
    pub floating: bool,
    pub material: Material,
    pub dark: bool,
    pub glass: Glass,
    /// Relative tint density (`1.0` at default opacity setting).
    pub opacity: f32,
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color {
        A: a,
        R: r,
        G: g,
        B: b,
    }
}

/// Highlights at opposing edges and a quiet centre approximate curved glass,
/// matching `scene::LENS_COATING` in the dock.
const LENS_COATING: [(f32, Color); 5] = [
    (0.0, rgba(255, 255, 255, 76)),
    (0.22, rgba(255, 255, 255, 12)),
    (0.48, rgba(255, 255, 255, 0)),
    (0.76, rgba(0, 0, 0, 24)),
    (1.0, rgba(255, 255, 255, 48)),
];

/// Resolves `(tint, sheen, lens, rim)` matching `Theme::floating_panel_surface`
/// and `Theme::new` in `apps/dock/src/scene.rs`.
fn floating_surface(panel: PanelMaterial) -> (Color, u8, bool, [u8; 4]) {
    let light = !panel.dark;
    let translucent = panel.glass.is_translucent();
    let rim = match (panel.material, light) {
        (Material::Standard, _) => [150, 40, 30, 105],
        (Material::Frosted, true) => [190, 60, 50, 135],
        (Material::Frosted, false) => [115, 35, 28, 90],
        (Material::Clear, _) => [235, 80, 60, 190],
        (Material::LiquidGlass, _) if !translucent => [100, 30, 25, 70],
        (Material::LiquidGlass, true) => [245, 95, 25, 220],
        (Material::LiquidGlass, false) => [220, 70, 20, 185],
    };
    if !translucent {
        let solid = match (panel.material, light) {
            (Material::Standard, true) => rgba(226, 226, 228, 255),
            (Material::Standard, false) => rgba(44, 44, 46, 255),
            (Material::Frosted, true) => rgba(236, 238, 242, 255),
            (Material::Frosted, false) => rgba(40, 44, 52, 255),
            (Material::Clear, _) => rgba(38, 40, 46, 255),
            (Material::LiquidGlass, true) => rgba(230, 234, 240, 255),
            (Material::LiquidGlass, false) => rgba(34, 40, 50, 255),
        };
        return (solid, 0, false, rim);
    }
    let (base_tint, sheen) = if panel.glass.has_backdrop() {
        match (panel.material, light) {
            (Material::Standard, true) => (rgba(246, 246, 248, 152), 28),
            (Material::Standard, false) => (rgba(32, 32, 36, 136), 18),
            (Material::Frosted, true) => (rgba(248, 250, 253, 198), 34),
            (Material::Frosted, false) => (rgba(34, 38, 46, 194), 22),
            (Material::Clear, _) => (rgba(24, 26, 32, 46), 56),
            (Material::LiquidGlass, true) => (rgba(245, 249, 255, 68), 76),
            (Material::LiquidGlass, false) => (rgba(22, 28, 38, 80), 60),
        }
    } else {
        match (panel.material, light) {
            (Material::Standard, true) => (rgba(246, 246, 248, 224), 28),
            (Material::Standard, false) => (rgba(32, 32, 36, 218), 18),
            (Material::Frosted, true) => (rgba(248, 250, 253, 236), 34),
            (Material::Frosted, false) => (rgba(34, 38, 46, 232), 22),
            (Material::Clear, _) => (rgba(24, 26, 32, 184), 56),
            (Material::LiquidGlass, true) => (rgba(245, 249, 255, 206), 76),
            (Material::LiquidGlass, false) => (rgba(22, 28, 38, 208), 60),
        }
    };
    let scaled_a = (f32::from(base_tint.A) * panel.opacity)
        .round()
        .clamp(24.0, 248.0) as u8;
    let tint = Color {
        A: scaled_a,
        ..base_tint
    };
    (tint, sheen, panel.material == Material::LiquidGlass, rim)
}

pub struct Surface {
    target: DesktopWindowTarget,
    root: ContainerVisual,
    clipped: ContainerVisual,
    backdrop: SpriteVisual,
    tint: SpriteVisual,
    lens: SpriteVisual,
    sheen: SpriteVisual,
    content: SpriteVisual,
    outline: CompositionRoundedRectangleGeometry,
    rim: ShapeVisual,
    rim_geometry: CompositionRoundedRectangleGeometry,
    rim_shape: CompositionSpriteShape,
    /// What the visuals were last given, to change them only when they differ.
    size: (i32, i32),
    scale: f32,
    corner_radius: f32,
    backdrop_visible: bool,
    panel_material: Option<PanelMaterial>,
    base: Layer,
    /// The launcher's page and the one it is replacing, above the rest.
    pages: [(SpriteVisual, Layer); 2],
    current: Cell<usize>,
    /// The icon being held, beneath the page so a menu covers it.
    lift: (SpriteVisual, Layer),
}

/// A drawing surface and the size it has now.
struct Layer {
    drawing: CompositionDrawingSurface,
    size: Cell<(i32, i32)>,
}

impl Surface {
    /// Needs a dispatcher queue on this thread.
    pub fn new(window: HWND) -> Result<Self> {
        let compositor = Compositor::new()?;
        // SAFETY: D3D writes only to the output slot, and the devices are kept
        // alive by the graphics device made from them.
        let graphics = unsafe {
            let mut d3d = None;
            // Drawn in software, as the dock does, to hold less memory.
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                None,
            )?;
            let dxgi: IDXGIDevice = d3d.ok_or_else(windows::core::Error::empty)?.cast()?;
            let d2d = D2D1CreateDevice(&dxgi, None)?;
            compositor
                .cast::<ICompositorInterop>()?
                .CreateGraphicsDevice(&d2d)?
        };
        let layer = || -> Result<Layer> {
            Ok(Layer {
                drawing: graphics.CreateDrawingSurface(
                    Size {
                        Width: 1.0,
                        Height: 1.0,
                    },
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    DirectXAlphaMode::Premultiplied,
                )?,
                size: Cell::new((1, 1)),
            })
        };
        let base = layer()?;
        let root = compositor.CreateContainerVisual()?;
        let clipped = compositor.CreateContainerVisual()?;
        let outline = compositor.CreateRoundedRectangleGeometry()?;
        clipped.SetClip(&compositor.CreateGeometricClipWithGeometry(&outline)?)?;
        let backdrop = compositor.CreateSpriteVisual()?;
        backdrop.SetBrush(&compositor.CreateHostBackdropBrush()?)?;
        let tint = compositor.CreateSpriteVisual()?;
        tint.SetIsVisible(false)?;
        let lens = compositor.CreateSpriteVisual()?;
        let lens_brush = compositor.CreateLinearGradientBrush()?;
        lens_brush.SetStartPoint(Vector2::new(0.5, 0.0))?;
        lens_brush.SetEndPoint(Vector2::new(0.5, 1.0))?;
        let lens_stops = lens_brush.ColorStops()?;
        for (at, color) in LENS_COATING {
            lens_stops.Append(&compositor.CreateColorGradientStopWithOffsetAndColor(at, color)?)?;
        }
        lens.SetBrush(&lens_brush)?;
        lens.SetIsVisible(false)?;
        let sheen = compositor.CreateSpriteVisual()?;
        sheen.SetIsVisible(false)?;
        let content = compositor.CreateSpriteVisual()?;
        content.SetBrush(&compositor.CreateSurfaceBrushWithSurface(&base.drawing)?)?;
        let clipped_children = clipped.Children()?;
        clipped_children.InsertAtTop(&backdrop)?;
        clipped_children.InsertAtTop(&tint)?;
        clipped_children.InsertAtTop(&lens)?;
        clipped_children.InsertAtTop(&sheen)?;
        clipped_children.InsertAtTop(&content)?;
        let page = || -> Result<(SpriteVisual, Layer)> {
            let layer = layer()?;
            let visual = compositor.CreateSpriteVisual()?;
            visual.SetBrush(&compositor.CreateSurfaceBrushWithSurface(&layer.drawing)?)?;
            visual.SetIsVisible(false)?;
            clipped_children.InsertAtTop(&visual)?;
            Ok((visual, layer))
        };
        let lift = page()?;
        let pages = [page()?, page()?];
        let rim_geometry = compositor.CreateRoundedRectangleGeometry()?;
        let rim_shape = compositor.CreateSpriteShapeWithGeometry(&rim_geometry)?;
        let rim = compositor.CreateShapeVisual()?;
        rim.Shapes()?.Append(&rim_shape)?;
        rim.SetIsVisible(false)?;
        root.Children()?.InsertAtTop(&clipped)?;
        root.Children()?.InsertAtTop(&rim)?;
        // SAFETY: `window` is our own and outlives this target.
        let target = unsafe {
            compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(window, true)?
        };
        target.SetRoot(&root)?;
        Ok(Self {
            target,
            root,
            clipped,
            backdrop,
            tint,
            lens,
            sheen,
            content,
            outline,
            rim,
            rim_geometry,
            rim_shape,
            size: (0, 0),
            scale: 0.0,
            corner_radius: -1.0,
            backdrop_visible: true,
            panel_material: None,
            base,
            pages,
            current: Cell::new(0),
            lift,
        })
    }

    /// Stops any animation and leaves the picture shown or unseen.
    pub fn settle(&self, shown: bool) -> Result<()> {
        self.root.StopAnimation(h!("Opacity"))?;
        self.root.StopAnimation(h!("Scale"))?;
        self.root.SetScale(Vector3::new(1.0, 1.0, 1.0))?;
        // A page caught half way goes where it was headed.
        for (index, (visual, _)) in self.pages.iter().enumerate() {
            visual.StopAnimation(h!("Offset.X"))?;
            visual.StopAnimation(h!("Opacity"))?;
            visual.SetOffset(Vector3::new(0.0, 0.0, 0.0))?;
            visual.SetOpacity(1.0)?;
            if index != self.current.get() {
                visual.SetIsVisible(false)?;
            }
        }
        self.hide_lift()?;
        self.root.SetOpacity(if shown { 1.0 } else { 0.0 })
    }

    /// Fades and zooms the picture in, or out, about its middle.
    pub fn animate(&self, entering: bool) -> Result<()> {
        let (width, height) = self.base.size.get();
        self.root
            .SetCenterPoint(Vector3::new(width as f32 / 2.0, height as f32 / 2.0, 0.0))?;
        let compositor = self.root.Compositor()?;
        let milliseconds = if entering { APPEAR_MS } else { LEAVE_MS };
        let duration = TimeSpan {
            Duration: i64::from(milliseconds) * 10_000,
        };
        // Quick to start and gentle to stop.
        let ease = compositor
            .CreateCubicBezierEasingFunction(Vector2::new(0.2, 0.8), Vector2::new(0.2, 1.0))?;
        let (from, to) = if entering { (0.0, 1.0) } else { (1.0, 0.0) };
        let fade = compositor.CreateScalarKeyFrameAnimation()?;
        fade.InsertKeyFrame(0.0, from)?;
        fade.InsertKeyFrameWithEasingFunction(1.0, to, &ease)?;
        fade.SetDuration(duration)?;
        let size = |scale| Vector3::new(scale, scale, 1.0);
        let (from, to) = if entering { (ZOOM, 1.0) } else { (1.0, ZOOM) };
        let zoom = compositor.CreateVector3KeyFrameAnimation()?;
        zoom.InsertKeyFrame(0.0, size(from))?;
        zoom.InsertKeyFrameWithEasingFunction(1.0, size(to), &ease)?;
        zoom.SetDuration(duration)?;
        self.root.StartAnimation(h!("Opacity"), &fade)?;
        self.root.StartAnimation(h!("Scale"), &zoom)
    }

    /// Sizes the window's shape, then draws it with `paint`, which works in
    /// device independent pixels. `radius` is in those too. `backdrop` toggles
    /// the DWM host backdrop sprite independently of the D2D fill alpha so
    /// translucent themes never render a solid black host backdrop when DWM
    /// disables blur.
    pub fn draw(
        &mut self,
        (width, height): (i32, i32),
        scale: f32,
        radius: f32,
        backdrop: bool,
        panel: PanelMaterial,
        paint: impl FnOnce(&ID2D1RenderTarget) -> Result<()>,
    ) -> Result<()> {
        let size_changed = (width, height) != self.size;
        let scale_changed = (scale - self.scale).abs() > f32::EPSILON;
        let corner_radius = radius * scale;
        let radius_changed = (corner_radius - self.corner_radius).abs() > f32::EPSILON;
        if size_changed {
            let size = Vector2::new(width as f32, height as f32);
            self.root.SetSize(size)?;
            self.clipped.SetSize(size)?;
            self.backdrop.SetSize(size)?;
            self.tint.SetSize(size)?;
            self.lens.SetSize(size)?;
            self.sheen.SetSize(size)?;
            self.content.SetSize(size)?;
            self.outline.SetSize(size)?;
            self.rim.SetSize(size)?;
            self.size = (width, height);
        }
        if backdrop != self.backdrop_visible {
            self.backdrop.SetIsVisible(backdrop)?;
            self.backdrop_visible = backdrop;
        }
        if radius_changed {
            self.outline
                .SetCornerRadius(Vector2::new(corner_radius, corner_radius))?;
            self.corner_radius = corner_radius;
        }
        if size_changed || scale_changed || radius_changed {
            let stroke = scale.max(1.0);
            let half = stroke / 2.0;
            self.rim_geometry.SetOffset(Vector2::new(half, half))?;
            self.rim_geometry.SetSize(Vector2::new(
                (width as f32 - stroke).max(0.0),
                (height as f32 - stroke).max(0.0),
            ))?;
            let rim_r = (corner_radius - half).max(0.0);
            self.rim_geometry
                .SetCornerRadius(Vector2::new(rim_r, rim_r))?;
            self.rim_shape.SetStrokeThickness(stroke)?;
            self.scale = scale;
        }
        if self.panel_material != Some(panel) {
            self.apply_panel_material(panel)?;
            self.panel_material = Some(panel);
        }
        self.base.draw((width, height), scale, paint)
    }

    fn apply_panel_material(&self, panel: PanelMaterial) -> Result<()> {
        if !panel.floating {
            self.tint.SetIsVisible(false)?;
            self.lens.SetIsVisible(false)?;
            self.sheen.SetIsVisible(false)?;
            self.rim.SetIsVisible(false)?;
            return Ok(());
        }
        let compositor = self.root.Compositor()?;
        let (tint_color, sheen_alpha, show_lens, rim_alphas) = floating_surface(panel);
        self.tint
            .SetBrush(&compositor.CreateColorBrushWithColor(tint_color)?)?;
        self.tint.SetIsVisible(true)?;
        self.lens.SetIsVisible(show_lens)?;
        if sheen_alpha > 0 {
            let sheen_brush = compositor.CreateLinearGradientBrush()?;
            sheen_brush.SetStartPoint(Vector2::new(0.5, 0.0))?;
            sheen_brush.SetEndPoint(Vector2::new(0.5, 1.0))?;
            let stops = sheen_brush.ColorStops()?;
            stops.Append(&compositor.CreateColorGradientStopWithOffsetAndColor(
                0.0,
                rgba(255, 255, 255, sheen_alpha),
            )?)?;
            let falloff = if show_lens { 0.22 } else { 0.55 };
            stops.Append(
                &compositor
                    .CreateColorGradientStopWithOffsetAndColor(falloff, rgba(255, 255, 255, 0))?,
            )?;
            self.sheen.SetBrush(&sheen_brush)?;
            self.sheen.SetIsVisible(true)?;
        } else {
            self.sheen.SetIsVisible(false)?;
        }
        let rim_brush = compositor.CreateLinearGradientBrush()?;
        rim_brush.SetStartPoint(Vector2::new(0.0, 0.0))?;
        rim_brush.SetEndPoint(Vector2::new(1.0, 1.0))?;
        rim_brush.SetInterpolationSpace(CompositionColorSpace::RgbLinear)?;
        let rim_stops = rim_brush.ColorStops()?;
        for (at, alpha) in [0.0, 0.35, 0.65, 1.0].into_iter().zip(rim_alphas) {
            rim_stops.Append(
                &compositor
                    .CreateColorGradientStopWithOffsetAndColor(at, rgba(255, 255, 255, alpha))?,
            )?;
        }
        self.rim_shape.SetStrokeBrush(&rim_brush)?;
        self.rim.SetIsVisible(true)?;
        Ok(())
    }

    /// Rebinds the DWM host backdrop brush so a stale brush after hiding or
    /// theme/wallpaper changes blurs the live desktop on both Win10 and Win11.
    pub fn refresh_backdrop(&self) -> Result<()> {
        let compositor = self.root.Compositor()?;
        self.backdrop
            .SetBrush(&compositor.CreateHostBackdropBrush()?)
    }

    /// Keeps the picture of the page showing, so another can be drawn beside
    /// it and slid in.
    pub fn turn_page(&self) {
        self.current.set(1 - self.current.get());
    }

    /// Draws the page over what `draw` drew.
    pub fn draw_page(
        &self,
        (width, height): (i32, i32),
        scale: f32,
        paint: impl FnOnce(&ID2D1RenderTarget) -> Result<()>,
    ) -> Result<()> {
        let (visual, layer) = &self.pages[self.current.get()];
        layer.draw((width, height), scale, paint)?;
        visual.SetSize(Vector2::new(width as f32, height as f32))?;
        visual.SetIsVisible(true)
    }

    /// Draws the held icon as a square of `side` pixels at `at`.
    pub fn draw_lift(
        &self,
        at: (f32, f32),
        side: i32,
        scale: f32,
        paint: impl FnOnce(&ID2D1RenderTarget) -> Result<()>,
    ) -> Result<()> {
        let (visual, layer) = &self.lift;
        layer.draw((side, side), scale, paint)?;
        let half = side as f32 / 2.0;
        visual.SetSize(Vector2::new(side as f32, side as f32))?;
        visual.SetOffset(Vector3::new(at.0, at.1, 0.0))?;
        visual.SetCenterPoint(Vector3::new(half, half, 0.0))?;
        visual.SetIsVisible(true)
    }

    pub fn hide_lift(&self) -> Result<()> {
        let (visual, _) = &self.lift;
        visual.StopAnimation(h!("Scale"))?;
        visual.SetScale(Vector3::new(1.0, 1.0, 1.0))?;
        visual.SetIsVisible(false)
    }

    /// Sinks the held icon while the button is down.
    pub fn press(&self, milliseconds: u32) -> Result<()> {
        self.scale_lift(&[(1.0, PRESSED)], milliseconds)
    }

    /// Springs the held icon up as its menu opens.
    pub fn pop(&self) -> Result<()> {
        self.scale_lift(&[(0.6, SPRUNG), (1.0, LIFTED)], POP_MS)
    }

    /// Eases the held icon back to its own size.
    pub fn drop_back(&self, milliseconds: u32) -> Result<()> {
        self.scale_lift(&[(1.0, 1.0)], milliseconds)
    }

    fn scale_lift(&self, steps: &[(f32, f32)], milliseconds: u32) -> Result<()> {
        let compositor = self.root.Compositor()?;
        // Soft at both ends.
        let ease = compositor
            .CreateCubicBezierEasingFunction(Vector2::new(0.35, 0.0), Vector2::new(0.25, 1.0))?;
        let motion = compositor.CreateVector3KeyFrameAnimation()?;
        motion.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
        for &(at, size) in steps {
            motion.InsertKeyFrameWithEasingFunction(at, Vector3::new(size, size, 1.0), &ease)?;
        }
        motion.SetDuration(TimeSpan {
            Duration: i64::from(milliseconds) * 10_000,
        })?;
        self.lift.0.StartAnimation(h!("Scale"), &motion)
    }

    pub fn hide_pages(&self) -> Result<()> {
        for (visual, _) in &self.pages {
            visual.SetIsVisible(false)?;
        }
        Ok(())
    }

    /// Slides the page just drawn in beside the one before it, which leaves
    /// the other way, each fading with its distance from the middle. `towards`
    /// is 1 going on to a later page and -1 going back, and `travel` is how
    /// far apart the pages are, in pixels.
    pub fn slide(&self, towards: f32, travel: f32) -> Result<()> {
        let compositor = self.root.Compositor()?;
        let current = self.current.get();
        let (incoming, outgoing) = (&self.pages[current].0, &self.pages[1 - current].0);
        // Gently away and a long soft landing.
        let ease = compositor
            .CreateCubicBezierEasingFunction(Vector2::new(0.25, 0.1), Vector2::new(0.2, 1.0))?;
        let motion = compositor.CreateScalarKeyFrameAnimation()?;
        // From wherever it is, if the last turn is still under way.
        motion.InsertExpressionKeyFrame(0.0, h!("this.StartingValue"))?;
        motion.InsertKeyFrameWithEasingFunction(1.0, -towards * travel, &ease)?;
        motion.SetDuration(TimeSpan {
            Duration: i64::from(SLIDE_MS) * 10_000,
        })?;
        outgoing.StartAnimation(h!("Offset.X"), &motion)?;
        // The new page keeps its place beside the old one all the way.
        let beside =
            compositor.CreateExpressionAnimationWithExpression(h!("out.Offset.X + gap"))?;
        beside.SetReferenceParameter(h!("out"), outgoing)?;
        beside.SetScalarParameter(h!("gap"), towards * travel)?;
        incoming.StartAnimation(h!("Offset.X"), &beside)?;
        let fade = compositor.CreateExpressionAnimationWithExpression(h!(
            "Clamp(1.0 - Abs(this.Target.Offset.X) / travel, 0.0, 1.0)"
        ))?;
        fade.SetScalarParameter(h!("travel"), travel)?;
        incoming.StartAnimation(h!("Opacity"), &fade)?;
        outgoing.StartAnimation(h!("Opacity"), &fade)
    }
}

impl Layer {
    fn draw(
        &self,
        (width, height): (i32, i32),
        scale: f32,
        paint: impl FnOnce(&ID2D1RenderTarget) -> Result<()>,
    ) -> Result<()> {
        // Resizing throws the picture away, so not for every frame.
        if self.size.get() != (width, height) {
            self.drawing.Resize(SizeInt32 {
                Width: width,
                Height: height,
            })?;
            self.size.set((width, height));
        }
        let interop: ICompositionDrawingSurfaceInterop = self.drawing.cast()?;
        let mut offset = POINT::default();
        // SAFETY: BeginDraw and EndDraw are paired, and `offset` outlives the
        // call that writes it.
        unsafe {
            let context: ID2D1DeviceContext = interop.BeginDraw(None, &mut offset)?;
            let drawn = context.cast::<ID2D1RenderTarget>().and_then(|target| {
                target.SetDpi(96.0 * scale, 96.0 * scale);
                // The surface may be part of a larger one.
                target.SetTransform(&Matrix3x2::translation(
                    offset.x as f32 / scale,
                    offset.y as f32 / scale,
                ));
                // ClearType cannot blend onto a translucent background.
                target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                paint(&target)
            });
            let ended = interop.EndDraw();
            drawn.and(ended)
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // A window takes only one target, so this one must let go of it.
        if let Ok(closable) = self.target.cast::<IClosable>() {
            let _ = closable.Close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liquid_glass_floating_surface_matches_dock_panels() {
        let light = PanelMaterial {
            floating: true,
            material: Material::LiquidGlass,
            dark: false,
            glass: Glass::Blurred,
            opacity: 1.0,
        };
        let (tint, sheen, lens, rim) = floating_surface(light);
        assert_eq!((tint.R, tint.G, tint.B, tint.A), (245, 249, 255, 68));
        assert_eq!(sheen, 76);
        assert!(lens);
        assert_eq!(rim, [245, 95, 25, 220]);

        let dark = PanelMaterial {
            dark: true,
            ..light
        };
        let (tint, sheen, lens, rim) = floating_surface(dark);
        assert_eq!((tint.R, tint.G, tint.B, tint.A), (22, 28, 38, 80));
        assert_eq!(sheen, 60);
        assert!(lens);
        assert_eq!(rim, [220, 70, 20, 185]);
    }

    #[test]
    fn solid_floating_surface_disables_lens_and_sheen() {
        let solid = PanelMaterial {
            floating: true,
            material: Material::LiquidGlass,
            dark: true,
            glass: Glass::Solid,
            opacity: 1.0,
        };
        let (tint, sheen, lens, rim) = floating_surface(solid);
        assert_eq!(tint.A, 255);
        assert_eq!(sheen, 0);
        assert!(!lens);
        assert_eq!(rim, [100, 30, 25, 70]);
    }
}
