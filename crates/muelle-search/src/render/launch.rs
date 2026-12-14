//! Draws the full-screen launcher.

use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::D2D1_ROUNDED_RECT;
use windows::core::Result;
use windows_numerics::Matrix3x2;

use super::{Layout, Painter, View, color, glyph, rect};
use crate::launchpad::{self, Area, Choice, Heading, Slot};
use crate::search::{Entry, Kind};
use crate::state::Launch;
use crate::strings::Strings;

/// Radius of the results panel and the menus.
const PANEL_CORNER: f32 = 22.0;
/// Space around a held icon on its own layer.
pub(super) const LIFT_ROOM: f32 = 8.0;

fn of(area: Area) -> D2D_RECT_F {
    rect(
        area.left,
        area.top,
        area.left + area.width,
        area.top + area.height,
    )
}

fn label(choice: &Choice, strings: &Strings) -> &'static str {
    match choice {
        Choice::Lock => strings.lock,
        Choice::Sleep => strings.sleep,
        Choice::Hibernate => strings.hibernate,
        Choice::SignOut => strings.sign_out,
        Choice::Restart => strings.restart,
        Choice::UpdateAndRestart => strings.update_and_restart,
        Choice::ShutDown => strings.shut_down,
        Choice::UpdateAndShutDown => strings.update_and_shut_down,
        Choice::Pin(_) => strings.pin,
        Choice::Unpin(_) => strings.unpin,
        Choice::Open(_) => strings.open,
        Choice::RunAsAdmin(_) => strings.run_as_admin,
        Choice::Reveal(_) => strings.open_location,
        Choice::CopyPath(_) => strings.copy_path,
        Choice::Uninstall(_) => strings.uninstall,
        Choice::Hide(_) => strings.hide_app,
        Choice::Unhide(_) => strings.unhide_app,
        Choice::ShowHidden(true) => strings.show_hidden,
        Choice::ShowHidden(false) => strings.hide_hidden,
        Choice::AccountSettings => strings.account_settings,
    }
}

impl Painter<'_> {
    pub(super) fn draw_launchpad(
        &mut self,
        view: &View,
        launch: &Launch,
        chip_areas: &[D2D_RECT_F],
    ) -> Result<()> {
        if launch.panel {
            // SAFETY: Drawing on the surface of the frame in progress.
            unsafe { self.target.surface.Clear(Some(&color(0, 0, 0, 0.0))) };
            let panel = rect(0.0, 0.0, launch.width, launch.height);
            self.fill(panel, self.look.corners, self.palette.background);
            self.outline_rim(panel, self.look.corners);
        } else {
            let alpha = if self.look.glass.is_translucent() {
                0.72
            } else {
                1.0
            };
            // The wallpaper keeps its colours, only darker or paler. Without it,
            // a colour of our own hides what is behind.
            let shade = match (self.look.mirrored, self.look.dark) {
                (true, true) => color(0, 0, 0, self.look.dim),
                (true, false) => color(255, 255, 255, self.look.dim),
                (false, true) => color(24, 20, 86, alpha),
                (false, false) => color(226, 232, 246, alpha),
            };
            // SAFETY: Drawing on the surface of the frame in progress.
            unsafe { self.target.surface.Clear(Some(&shade)) };
        }
        if !view.field.is_empty() {
            self.draw_results(view, launch, chip_areas)?;
            self.draw_popup(view, launch);
            return Ok(());
        }

        if launch.panel {
            let m = launch.panel_metrics();
            let divider_y = launch.height - m.footer_h;
            self.fill(
                rect(m.pad, divider_y, launch.width - m.pad, divider_y + 1.0),
                0.0,
                self.palette.line,
            );
        }

        // What stays put while the pages slide past (or scroll).
        let screen = launch.screen();
        for &(slot, area) in &screen.cells {
            match slot {
                Slot::Search => self.draw_pill(view, area),
                Slot::Page(i) => {
                    let (x, y) = (
                        area.left + (area.width - 8.0) / 2.0,
                        area.top + (area.height - 8.0) / 2.0,
                    );
                    let dot = if i == launch.page {
                        self.palette.text
                    } else {
                        self.palette.faint
                    };
                    self.fill(rect(x, y, x + 8.0, y + 8.0), 4.0, dot);
                }
                Slot::User => {
                    let avatar = (area.height - 6.0).clamp(28.0, 36.0);
                    let x = area.left;
                    let y = area.top + (area.height - avatar) / 2.0;
                    self.fill(
                        rect(x, y, x + avatar, y + avatar),
                        avatar / 2.0,
                        self.palette.chip,
                    );
                    let initial: String = launch.user.chars().take(1).collect();
                    self.text(
                        &initial.to_uppercase(),
                        &self.formats.label,
                        rect(x, y, x + avatar, y + avatar),
                        self.palette.text,
                    );
                    self.text(
                        &launch.user,
                        &self.formats.name,
                        rect(x + avatar + 10.0, y, area.left + area.width, y + avatar),
                        self.palette.text,
                    );
                }
                Slot::Power => {
                    self.fill(of(area), area.height / 2.0, self.palette.chip);
                    self.text("\u{E7E8}", &self.formats.glyph, of(area), self.palette.text);
                    if launch.power_options.has_pending_update() {
                        // Windows 11-style amber update indicator dot on the power button.
                        let dot = 8.0;
                        let dx = area.left + area.width - dot - 2.0;
                        let dy = area.top + 2.0;
                        self.fill(
                            rect(dx, dy, dx + dot, dy + dot),
                            dot / 2.0,
                            color(245, 158, 11, 1.0),
                        );
                    }
                }
                Slot::Pinned(_) | Slot::Recommended(_) | Slot::App(_) => {}
            }
        }
        Ok(())
    }

    /// The apps and files of one page (or the single scrollable viewport in
    /// panel mode), and any menu open over them, on a layer of their own.
    pub(super) fn draw_page(&mut self, view: &View, launch: &Launch) -> Result<()> {
        // SAFETY: Drawing on the surface of the frame in progress.
        unsafe { self.target.surface.Clear(Some(&color(0, 0, 0, 0.0))) };
        let screen = launch.screen();
        let clip = screen.viewport;
        if let Some((vt, vb)) = clip {
            // SAFETY: Paired with PopAxisAlignedClip below on the same surface.
            unsafe {
                self.target
                    .surface
                    .PushAxisAlignedClip(&rect(0.0, vt, launch.width, vb), Default::default());
            }
        }
        let visible =
            |area: Area| clip.is_none_or(|(vt, vb)| area.top + area.height >= vt && area.top <= vb);
        for &(heading, area) in &screen.headings {
            if !visible(area) {
                continue;
            }
            let title = match heading {
                Heading::Pinned => view.strings.pinned,
                Heading::Recommended => view.strings.recommended,
                Heading::AllApps => view.strings.all_apps,
            };
            self.text(title, &self.formats.section, of(area), self.palette.text);
        }
        let lifted = launch.hold.map(|(slot, _)| slot);
        let icon_size = launch.icon_size();
        for &(slot, area) in &screen.cells {
            if !visible(area) {
                continue;
            }
            let selected = launch.selected == Some(slot);
            // A held app's icon is drawn on a layer of its own.
            let held = lifted == Some(slot);
            match slot {
                Slot::Pinned(_) | Slot::App(_) => {
                    if let Some(app) = launch.entry(slot) {
                        let faded = launch.show_hidden && view.hidden.contains(&app.target);
                        self.draw_app(app, area, icon_size, selected, held, faded)?;
                    }
                }
                Slot::Recommended(i) => {
                    if let Some((file, when)) = launch.recommended.get(i) {
                        self.draw_recent(file, when, area, selected)?;
                    }
                }
                _ => {}
            }
        }
        if let Some((vt, vb)) = clip {
            // SAFETY: Matches PushAxisAlignedClip above.
            unsafe { self.target.surface.PopAxisAlignedClip() };
            // Sleek vertical scrollbar thumb along the right edge when scrollable.
            let vh = vb - vt;
            let max_scroll = screen.max_scroll();
            if max_scroll > 0.5 && vh > 0.0 {
                let thumb = (vh * vh / screen.content_height).clamp(28.0, vh);
                let offset = (vh - thumb) * (launch.scroll / max_scroll).clamp(0.0, 1.0);
                self.fill(
                    rect(
                        launch.width - 8.0,
                        vt + offset,
                        launch.width - 4.0,
                        vt + offset + thumb,
                    ),
                    2.0,
                    self.palette.faint,
                );
            }
        }
        self.draw_popup(view, launch);
        Ok(())
    }

    /// The empty search field.
    fn draw_pill(&self, view: &View, area: Area) {
        self.fill(of(area), area.height / 2.0, self.palette.chip);
        self.outline(of(area), area.height / 2.0);
        let (left, top, bottom) = (area.left, area.top, area.top + area.height);
        self.text(
            "\u{E721}",
            &self.formats.glyph,
            rect(left + 8.0, top, left + 40.0, bottom),
            self.palette.muted,
        );
        self.text(
            view.strings.search_apps,
            &self.formats.name,
            rect(left + 48.0, top, left + area.width - 12.0, bottom),
            self.palette.muted,
        );
        if view.caret_visible {
            self.fill(
                rect(left + 45.0, top + 11.0, left + 46.5, bottom - 11.0),
                0.0,
                self.palette.text,
            );
        }
    }

    /// The icon of an app being held.
    pub(super) fn draw_held(
        &mut self,
        app: &Entry,
        icon_size: f32,
        (x, y): (f32, f32),
    ) -> Result<()> {
        // SAFETY: Drawing on the surface of the frame in progress.
        unsafe { self.target.surface.Clear(Some(&color(0, 0, 0, 0.0))) };
        let (left, top) = (LIFT_ROOM + x, LIFT_ROOM + y);
        let icon = rect(left, top, left + icon_size, top + icon_size);
        self.draw_tile(&launchpad::large(&app.target), icon)?;
        Ok(())
    }

    fn draw_app(
        &mut self,
        app: &Entry,
        area: Area,
        icon_size: f32,
        selected: bool,
        held: bool,
        faded: bool,
    ) -> Result<()> {
        let top_pad = if icon_size < 42.0 {
            5.0
        } else if icon_size < 60.0 {
            8.0
        } else {
            10.0
        };
        let left = area.left + (area.width - icon_size) / 2.0;
        let icon = rect(
            left,
            area.top + top_pad,
            left + icon_size,
            area.top + top_pad + icon_size,
        );
        if selected && !held {
            let pad = if icon_size < 42.0 {
                4.0
            } else if icon_size < 60.0 {
                6.0
            } else {
                8.0
            };
            let corner = if icon_size < 60.0 { 12.0 } else { 18.0 };
            let around = rect(
                icon.left - pad,
                icon.top - pad,
                icon.right + pad,
                icon.bottom + pad,
            );
            self.fill(around, corner, self.palette.chip);
            self.outline(around, corner);
        }
        if !held && !self.draw_tile(&launchpad::large(&app.target), icon)? {
            self.fill(
                icon,
                if icon_size < 60.0 { 10.0 } else { 16.0 },
                self.palette.chip,
            );
            self.text(
                glyph(Kind::App),
                &self.formats.glyph,
                icon,
                self.palette.text,
            );
        }
        let label_top = icon.bottom + if icon_size < 42.0 { 3.0 } else { 4.0 };
        let name = rect(
            area.left + 4.0,
            label_top,
            area.left + area.width - 4.0,
            (label_top + 22.0).min(area.top + area.height),
        );
        let ink = if faded {
            self.palette.faint
        } else {
            self.palette.text
        };
        self.text(&app.name, &self.formats.label, name, ink);
        Ok(())
    }

    /// An app's icon as the dock shows it: on the tile the settings choose,
    /// or as it is. `false` until the icon has been read.
    fn draw_tile(&mut self, key: &str, area: D2D_RECT_F) -> Result<bool> {
        let (mut dpi, mut unused) = (96.0, 96.0);
        // SAFETY: Reading our own surface's density.
        unsafe { self.target.surface.GetDpi(&mut dpi, &mut unused) };
        let side = ((area.right - area.left) * dpi / 96.0).round() as u32;
        let tile = self.look.tiles.map(|style| (style, side));
        let Some(bitmap) = self.kept(key, tile)? else {
            return Ok(false);
        };
        self.draw_bitmap(&bitmap, area, None)?;
        Ok(true)
    }

    fn draw_recent(&mut self, file: &Entry, when: &str, area: Area, selected: bool) -> Result<()> {
        let (left, top) = (area.left + 8.0, area.top);
        let right = area.left + area.width - 8.0;
        if selected {
            self.fill(
                rect(left, top, right, top + area.height - 2.0),
                10.0,
                self.palette.chip,
            );
        }
        let icon_side = (area.height - 14.0).clamp(24.0, 32.0);
        let icon_top = top + (area.height - icon_side) / 2.0;
        let icon = rect(
            left + 10.0,
            icon_top,
            left + 10.0 + icon_side,
            icon_top + icon_side,
        );
        if !self.draw_icon(&launchpad::large(&file.target), icon)? {
            self.text(
                glyph(Kind::File),
                &self.formats.glyph,
                icon,
                self.palette.text,
            );
        }
        let text_left = icon.right + 10.0;
        let mid = top + area.height * 0.54;
        self.text(
            &file.name,
            &self.formats.name,
            rect(text_left, top + 3.0, right - 8.0, mid),
            self.palette.text,
        );
        self.text(
            when,
            &self.formats.detail,
            rect(text_left, mid - 1.0, right - 8.0, top + area.height - 3.0),
            self.palette.muted,
        );
        Ok(())
    }

    fn outline(&self, area: D2D_RECT_F, radius: f32) {
        // SAFETY: As in `draw_launchpad`.
        unsafe {
            self.target.brush.SetColor(&self.palette.line);
            let rounded = D2D1_ROUNDED_RECT {
                rect: area,
                radiusX: radius,
                radiusY: radius,
            };
            self.target
                .surface
                .DrawRoundedRectangle(&rounded, &self.target.brush, 1.0, None);
        }
    }

    fn outline_rim(&self, area: D2D_RECT_F, radius: f32) {
        // SAFETY: As in `draw_launchpad`.
        unsafe {
            self.target.brush.SetColor(&self.palette.rim);
            let inset = rect(
                area.left + 0.5,
                area.top + 0.5,
                area.right - 0.5,
                area.bottom - 0.5,
            );
            let rounded = D2D1_ROUNDED_RECT {
                rect: inset,
                radiusX: radius,
                radiusY: radius,
            };
            self.target
                .surface
                .DrawRoundedRectangle(&rounded, &self.target.brush, 1.0, None);
        }
    }

    /// The results of a search, in the shape of the search window.
    fn draw_results(
        &mut self,
        view: &View,
        launch: &Launch,
        chip_areas: &[D2D_RECT_F],
    ) -> Result<()> {
        if launch.panel {
            return self.draw_contents(view, chip_areas);
        }
        let layout = Layout::new(
            view.rows,
            view.panel_height,
            !view.chips.is_empty(),
            &self.look,
        );
        let (x, y) = launch.panel_origin(self.look.width);
        let mut before = Matrix3x2::default();
        // SAFETY: As in `draw_launchpad`; the transform is put back after.
        unsafe {
            self.target.surface.GetTransform(&mut before);
            let mut moved = before;
            moved.M31 += x;
            moved.M32 += y;
            self.target.surface.SetTransform(&moved);
        }
        let panel = rect(0.0, 0.0, self.look.width, layout.height);
        let mut behind = self.palette.background;
        behind.a = behind.a.max(0.9);
        self.fill(panel, PANEL_CORNER, behind);
        self.outline(panel, PANEL_CORNER);
        let drawn = self.draw_contents(view, chip_areas);
        // SAFETY: As above.
        unsafe { self.target.surface.SetTransform(&before) };
        drawn
    }

    fn draw_popup(&self, view: &View, launch: &Launch) {
        let Some(popup) = &launch.popup else {
            return;
        };
        let (width, height) = (launch.width, launch.height);
        let area = of(popup.area(width, height));
        let mut behind = self.palette.background;
        behind.a = 0.97;
        self.fill(area, 14.0, behind);
        self.outline(area, 14.0);
        for (index, choice) in popup.items.iter().enumerate() {
            let row = popup.row(index, width, height);
            let hovered = popup.hovered == Some(index);
            if hovered {
                self.fill(of(row), 9.0, self.palette.accent);
            }
            let ink = if hovered {
                self.palette.on_accent
            } else {
                self.palette.text
            };
            let text = match choice {
                // Asked by name, so the wrong thing is not removed.
                Choice::Uninstall(removal) if launch.confirming == Some(index) => {
                    let verb = view.strings.uninstall.trim_end_matches('…');
                    format!("{verb} {}?", removal.name().unwrap_or_default())
                }
                _ if launch.confirming == Some(index) => view.strings.confirm.to_string(),
                _ => label(choice, view.strings).to_string(),
            };
            let text_left = if choice.installs_updates() && launch.confirming != Some(index) {
                let dot = 7.0;
                let dx = row.left + 12.0;
                let dy = row.top + (row.height - dot) / 2.0;
                let dot_color = if hovered {
                    self.palette.on_accent
                } else {
                    color(245, 158, 11, 1.0)
                };
                self.fill(rect(dx, dy, dx + dot, dy + dot), dot / 2.0, dot_color);
                row.left + 26.0
            } else {
                row.left + 12.0
            };
            let inside = rect(
                text_left,
                row.top,
                row.left + row.width - 8.0,
                row.top + row.height,
            );
            self.text(&text, &self.formats.name, inside, ink);
        }
    }
}
