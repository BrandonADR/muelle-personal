//! What the launcher shows while it is open.

use muelle_shell::session::PowerOptions;

use crate::launchpad::{self, ICON, PanelMetrics, Popup, SEARCH_TOP, Screen, Slot};
use crate::search::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// The button is down on it.
    Pressed,
    /// Its menu is open.
    Open,
    /// Let go, on its way back.
    Dropping,
}

/// How long a let go icon takes to settle back.
pub const DROP_MS: u32 = 220;
/// How long the button is held on an item before its menu opens.
pub const HOLD_MS: u32 = 450;

pub struct Launch {
    /// The screen's (or floating panel's) size, in device independent pixels.
    pub width: f32,
    pub height: f32,
    /// `true` for the floating Start Menu panel above the dock; `false` for
    /// full-screen Launchpad.
    pub panel: bool,
    pub pinned: Vec<Entry>,
    /// Files opened lately, each with when.
    pub recommended: Vec<(Entry, String)>,
    pub apps: Vec<Entry>,
    pub page: usize,
    /// Vertical scroll offset (logical px) used by the single-tab floating panel.
    pub scroll: f32,
    pub selected: Option<Slot>,
    pub popup: Option<Popup>,
    /// The menu item waiting for a second click.
    pub confirming: Option<usize>,
    pub user: String,
    /// Hidden apps are listed, to bring them back.
    pub show_hidden: bool,
    /// The app whose icon is off its place on the grid.
    pub hold: Option<(Slot, Held)>,
    /// Native Windows power options (reflecting pending Windows Updates / Hibernate).
    pub power_options: PowerOptions,
}

impl Launch {
    pub fn screen(&self) -> Screen {
        if self.panel {
            launchpad::panel_screen(
                self.width,
                self.height,
                self.pinned.len(),
                self.recommended.len(),
                self.apps.len(),
                self.page,
                self.scroll,
            )
        } else {
            launchpad::screen(
                self.width,
                self.height,
                self.pinned.len(),
                self.recommended.len(),
                self.apps.len(),
                self.page,
            )
        }
    }

    /// Scrolls the floating panel vertically by `delta` logical pixels.
    /// Returns `true` if the scroll position changed.
    pub fn scroll_by(&mut self, delta: f32) -> bool {
        if !self.panel {
            return false;
        }
        let max = self.screen().max_scroll();
        let next = (self.scroll + delta).clamp(0.0, max);
        if (next - self.scroll).abs() < 0.5 {
            return false;
        }
        self.scroll = next;
        true
    }

    /// Adjusts `scroll` so `slot` is comfortably visible inside the panel viewport.
    pub fn ensure_visible(&mut self, slot: Slot) {
        if !self.panel {
            return;
        }
        let screen = self.screen();
        let (Some((vt, vb)), Some(area)) = (screen.viewport, screen.area(slot)) else {
            return;
        };
        let max = screen.max_scroll();
        if area.top < vt {
            self.scroll = (self.scroll - (vt - area.top)).clamp(0.0, max);
        } else if area.top + area.height > vb {
            self.scroll = (self.scroll + (area.top + area.height - vb)).clamp(0.0, max);
        }
    }

    pub fn icon_size(&self) -> f32 {
        if self.panel {
            PanelMetrics::for_size(self.width, self.height).icon_size
        } else {
            ICON
        }
    }

    pub fn panel_metrics(&self) -> PanelMetrics {
        PanelMetrics::for_size(self.width, self.height)
    }

    /// Where the results panel of a search goes.
    pub fn panel_origin(&self, panel_width: f32) -> (f32, f32) {
        if self.panel {
            (0.0, 0.0)
        } else {
            ((self.width - panel_width) / 2.0, SEARCH_TOP - 8.0)
        }
    }

    pub fn entry(&self, slot: Slot) -> Option<&Entry> {
        match slot {
            Slot::Pinned(i) => self.pinned.get(i),
            Slot::Recommended(i) => self.recommended.get(i).map(|(entry, _)| entry),
            Slot::App(i) => self.apps.get(i),
            _ => None,
        }
    }

    pub fn turn(&mut self, pages: isize) {
        let last = self.screen().pages.saturating_sub(1);
        let next = self.page.saturating_add_signed(pages).min(last);
        if next != self.page {
            self.page = next;
            self.scroll = 0.0;
            self.selected = None;
            self.hold = None;
        } else if self.panel {
            let max = self.screen().max_scroll();
            self.scroll = self.scroll.clamp(0.0, max);
        }
    }

    /// Lets go of the icon whose menu has closed, or which was `released`
    /// before one opened. `true` if it now has to settle back.
    pub fn let_go(&mut self, released: bool) -> bool {
        let Some((slot, held)) = self.hold else {
            return false;
        };
        let closed = held == Held::Open && self.popup.is_none();
        if !closed && !(released && held == Held::Pressed) {
            return false;
        }
        self.hold = Some((slot, Held::Dropping));
        // No highlight appears around it until the pointer moves again.
        self.selected = None;
        true
    }
}
