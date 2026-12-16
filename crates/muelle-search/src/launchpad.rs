//! The full-screen launcher: what it lists and where everything goes. The
//! sections are those of the Start menu (Pinned, Recommended, All apps, the
//! user and the power button) in the shape of macOS's Launchpad.

use std::path::{Path, PathBuf};

use muelle_shell::session::PowerOptions;

use crate::search::{Entry, Kind};
use crate::uninstall::Removal;

/// The key under which the large icon of `target` is asked for and kept.
pub fn large(target: &str) -> String {
    format!("{LARGE}{target}")
}

pub const LARGE: &str = "large|";

pub const ICON: f32 = 72.0;
/// Maximum floating Start Menu panel dimensions (used on 1080p/2K+ monitors).
pub const PANEL_WIDTH: f32 = 640.0;
pub const PANEL_HEIGHT: f32 = 660.0;
pub const PANEL_ICON: f32 = 44.0;
pub const PANEL_FOOTER_HEIGHT: f32 = 56.0;

/// Responsive layout metrics for the floating Start Menu panel so that 2K/1080p
/// displays keep the roomy 640×660 layout while smaller monitors (e.g. 1366×768)
/// scale down proportionally without crowding or touching the menu bar / dock.
#[derive(Clone, Copy, Debug)]
pub struct PanelMetrics {
    pub pad: f32,
    pub top: f32,
    pub search_h: f32,
    pub content_gap: f32,
    pub header_h: f32,
    pub cell_h: f32,
    pub rec_h: f32,
    pub icon_size: f32,
    pub footer_h: f32,
    pub col_min_w: f32,
}

impl PanelMetrics {
    pub fn for_size(width: f32, height: f32) -> Self {
        let t_h = ((height - 460.0) / (620.0 - 460.0)).clamp(0.0, 1.0);
        let t_w = ((width - 480.0) / (620.0 - 480.0)).clamp(0.0, 1.0);
        let t = t_h.min(t_w);
        let lerp = |a: f32, b: f32| a + (b - a) * t;
        Self {
            pad: lerp(18.0, 24.0).round(),
            top: lerp(14.0, 18.0).round(),
            search_h: lerp(34.0, SEARCH_HEIGHT).round(),
            content_gap: lerp(10.0, 14.0).round(),
            header_h: lerp(22.0, 26.0).round(),
            cell_h: lerp(68.0, 82.0).round(),
            rec_h: lerp(40.0, 46.0).round(),
            icon_size: lerp(36.0, PANEL_ICON).round(),
            footer_h: lerp(48.0, PANEL_FOOTER_HEIGHT).round(),
            col_min_w: lerp(80.0, 94.0),
        }
    }
}

/// Computes the floating Start Menu panel size in logical pixels for a monitor's
/// work area. Keeps 640×660 on 2K/1080p@100% and scales smoothly on compact
/// screens such as 1366×768.
pub fn panel_dimensions(screen_w: f32, work_h: f32, avail_w: f32, avail_h: f32) -> (f32, f32) {
    let target_w = (screen_w * 0.40).clamp(440.0, PANEL_WIDTH);
    let target_h = (work_h * 0.66).clamp(400.0, PANEL_HEIGHT);
    let panel_w = target_w.min(avail_w).max(360.0).round();
    let panel_h = target_h.min(avail_h).max(380.0).round();
    (panel_w, panel_h)
}
const CELL_WIDTH: f32 = 140.0;
const CELL_HEIGHT: f32 = 122.0;
const MAX_COLUMNS: usize = 8;
const SIDE: f32 = 80.0;
pub const SEARCH_TOP: f32 = 52.0;
const SEARCH_WIDTH: f32 = 360.0;
const SEARCH_HEIGHT: f32 = 40.0;
const CONTENT_TOP: f32 = 116.0;
const HEADER: f32 = 30.0;
const RECOMMENDED_HEIGHT: f32 = 52.0;
const RECOMMENDED_COLUMNS: usize = 3;
/// Left free at the bottom for the page dots and the dock.
const BOTTOM: f32 = 150.0;
const FOOTER: f32 = 44.0;
/// The most the user's name takes, its picture included.
const USER_WIDTH: f32 = 320.0;
const POPUP_WIDTH: f32 = 300.0;
const POPUP_ROW: f32 = 36.0;
pub const POPUP_PADDING: f32 = 6.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Search,
    Pinned(usize),
    Recommended(usize),
    App(usize),
    Page(usize),
    User,
    Power,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl Area {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.left + self.width && y >= self.top && y < self.top + self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Heading {
    Pinned,
    Recommended,
    AllApps,
}

/// One page of the launcher (or one of the two tabs in panel mode).
#[derive(Default)]
pub struct Screen {
    pub cells: Vec<(Slot, Area)>,
    pub headings: Vec<(Heading, Area)>,
    pub pages: usize,
    /// Vertical scroll viewport `(top, bottom)` in floating panel mode.
    pub viewport: Option<(f32, f32)>,
    /// Total height of the scrollable content inside `viewport`.
    pub content_height: f32,
}

impl Screen {
    pub fn at(&self, x: f32, y: f32) -> Option<Slot> {
        self.cells
            .iter()
            .find(|(slot, area)| {
                let scrollable =
                    matches!(slot, Slot::Pinned(_) | Slot::Recommended(_) | Slot::App(_));
                if scrollable
                    && let Some((vt, vb)) = self.viewport
                    && (y < vt || y >= vb)
                {
                    return false;
                }
                area.contains(x, y)
            })
            .map(|&(slot, _)| slot)
    }

    pub fn max_scroll(&self) -> f32 {
        match self.viewport {
            Some((vt, vb)) => (self.content_height - (vb - vt)).max(0.0),
            None => 0.0,
        }
    }

    pub fn area(&self, slot: Slot) -> Option<Area> {
        self.cells
            .iter()
            .find(|&&(s, _)| s == slot)
            .map(|&(_, area)| area)
    }

    /// Where the arrow keys go from `from`: the nearest thing that can be
    /// opened in the direction `(dx, dy)`.
    pub fn neighbour(&self, from: Option<Slot>, dx: i32, dy: i32) -> Option<Slot> {
        let openable =
            |slot: &Slot| matches!(slot, Slot::Pinned(_) | Slot::Recommended(_) | Slot::App(_));
        let Some(area) = from.and_then(|slot| self.area(slot)) else {
            return self.cells.iter().map(|&(s, _)| s).find(openable);
        };
        let middle = |a: Area| (a.left + a.width / 2.0, a.top + a.height / 2.0);
        let (x, y) = middle(area);
        self.cells
            .iter()
            .filter(|(slot, _)| openable(slot))
            .filter_map(|&(slot, other)| {
                let (ox, oy) = middle(other);
                let along = (ox - x) * dx as f32 + (oy - y) * dy as f32;
                let across = ((ox - x) * dy as f32).abs() + ((oy - y) * dx as f32).abs();
                // Left and right stay in their row.
                let allowed = along > 1.0 && (dx == 0 || across < 1.0);
                allowed.then_some((slot, along + across / 4.0))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(slot, _)| slot)
            .or(from)
    }
}

/// Lays out page `page` on a screen `width` by `height`.
pub fn screen(
    width: f32,
    height: f32,
    pinned: usize,
    recommended: usize,
    apps: usize,
    page: usize,
) -> Screen {
    let columns = (((width - 2.0 * SIDE) / CELL_WIDTH) as usize).clamp(1, MAX_COLUMNS);
    let grid = columns as f32 * CELL_WIDTH;
    let left = (width - grid) / 2.0;
    let area = |left, top, width, height| Area {
        left,
        top,
        width,
        height,
    };
    let cell = |index: usize, top: f32| {
        area(
            left + (index % columns) as f32 * CELL_WIDTH,
            top + (index / columns) as f32 * CELL_HEIGHT,
            CELL_WIDTH,
            CELL_HEIGHT,
        )
    };
    let bottom = height - BOTTOM;

    let mut screen = Screen::default();
    screen.cells.push((
        Slot::Search,
        area(
            (width - SEARCH_WIDTH) / 2.0,
            SEARCH_TOP,
            SEARCH_WIDTH,
            SEARCH_HEIGHT,
        ),
    ));

    // The first page opens with the pinned and recommended sections, two
    // rows of each where the screen is tall enough, as Start shows them.
    let rows = if height < 860.0 { 1 } else { 2 };
    let pinned = pinned.min(rows * columns);
    let pinned_height = pinned.div_ceil(columns) as f32 * CELL_HEIGHT;
    let recommended = recommended.min(rows * RECOMMENDED_COLUMNS);
    let mut y = CONTENT_TOP;
    if pinned > 0 {
        y += HEADER + pinned_height;
    }
    if recommended > 0 {
        y += HEADER + recommended.div_ceil(RECOMMENDED_COLUMNS) as f32 * RECOMMENDED_HEIGHT;
    }
    let first_top = y + HEADER;
    let fitting = |top: f32| (((bottom - top) / CELL_HEIGHT).max(0.0) as usize) * columns;
    // On a small screen the first page may hold no more than its sections.
    let first = fitting(first_top);
    let later = fitting(CONTENT_TOP + HEADER).max(columns);
    screen.pages = 1 + apps.saturating_sub(first).div_ceil(later);
    let page = page.min(screen.pages - 1);

    let heading = |top| area(left + 16.0, top, grid - 32.0, HEADER);
    let mut y = CONTENT_TOP;
    if page == 0 {
        if pinned > 0 {
            screen.headings.push((Heading::Pinned, heading(y)));
            y += HEADER;
            screen
                .cells
                .extend((0..pinned).map(|i| (Slot::Pinned(i), cell(i, y))));
            y += pinned_height;
        }
        if recommended > 0 {
            screen.headings.push((Heading::Recommended, heading(y)));
            y += HEADER;
            let wide = grid / RECOMMENDED_COLUMNS as f32;
            screen.cells.extend((0..recommended).map(|i| {
                let place = area(
                    left + (i % RECOMMENDED_COLUMNS) as f32 * wide,
                    y + (i / RECOMMENDED_COLUMNS) as f32 * RECOMMENDED_HEIGHT,
                    wide,
                    RECOMMENDED_HEIGHT,
                );
                (Slot::Recommended(i), place)
            }));
            y += recommended.div_ceil(RECOMMENDED_COLUMNS) as f32 * RECOMMENDED_HEIGHT;
        }
    }
    let (start, count) = match page {
        0 => (0, first),
        _ => (first + (page - 1) * later, later),
    };
    let shown = apps.saturating_sub(start).min(count);
    if shown > 0 || page > 0 {
        screen.headings.push((Heading::AllApps, heading(y)));
    }
    y += HEADER;
    screen
        .cells
        .extend((0..shown).map(|i| (Slot::App(start + i), cell(i, y))));

    let dot = 22.0;
    let dots = if screen.pages > 1 { screen.pages } else { 0 };
    let from = (width - dots as f32 * dot) / 2.0;
    screen.cells.extend((0..dots).map(|i| {
        let place = area(from + i as f32 * dot, bottom + 10.0, dot, dot);
        (Slot::Page(i), place)
    }));
    // The user and the power button share the dots' row, above the dock,
    // which stays in front of the launcher along the bottom.
    let footer = bottom + 10.0 + (dot - FOOTER) / 2.0;
    let user = (from - 32.0 - 16.0).clamp(FOOTER, USER_WIDTH);
    screen
        .cells
        .push((Slot::User, area(32.0, footer, user, FOOTER)));
    screen.cells.push((
        Slot::Power,
        area(width - 32.0 - FOOTER, footer, FOOTER, FOOTER),
    ));
    screen
}

/// Lays out the floating Start Menu panel with exactly two tabs:
/// - Tab 0 (main): Pinned + Recommended.
/// - Tab 1: All installed apps in a single vertically scrollable view (no extra
///   horizontal pages).
pub fn panel_screen(
    width: f32,
    height: f32,
    pinned: usize,
    recommended: usize,
    apps: usize,
    page: usize,
    scroll: f32,
) -> Screen {
    const PANEL_REC_COLS: usize = 2;
    let m = PanelMetrics::for_size(width, height);
    let viewport_top = m.top + m.search_h + m.content_gap;

    let inner = (width - 2.0 * m.pad).max(160.0);
    let columns = ((inner / m.col_min_w) as usize).clamp(4, 6);
    let cell_w = inner / columns as f32;
    let footer_top = (height - m.footer_h).max(viewport_top + m.header_h);
    let viewport_bottom = (footer_top - 6.0).max(viewport_top);
    let viewport_h = (viewport_bottom - viewport_top).max(1.0);

    let area = |left, top, width, height| Area {
        left,
        top,
        width,
        height,
    };

    let rec_shown = recommended.min(6);
    let has_home = pinned > 0 || rec_shown > 0;
    let pages = if has_home && apps > 0 { 2 } else { 1 };
    let page = page.min(pages - 1);
    let showing_all_apps = page == 1 || !has_home;

    // Measure scrollable content height for the active tab.
    let mut doc_y = 0.0f32;
    let pinned_start = doc_y;
    let rec_start;
    if showing_all_apps {
        rec_start = 0.0;
        if apps > 0 {
            let apps_rows = apps.div_ceil(columns);
            doc_y += m.header_h + apps_rows as f32 * m.cell_h + 6.0;
        }
    } else {
        if pinned > 0 {
            let pinned_rows = pinned.div_ceil(columns);
            doc_y += m.header_h + pinned_rows as f32 * m.cell_h + 6.0;
        }
        rec_start = doc_y;
        if rec_shown > 0 {
            let rec_rows = rec_shown.div_ceil(PANEL_REC_COLS);
            doc_y += m.header_h + rec_rows as f32 * m.rec_h + 4.0;
        }
    }

    let content_height = doc_y;
    let max_scroll = (content_height - viewport_h).max(0.0);
    let clamped_scroll = scroll.clamp(0.0, max_scroll);
    let origin_y = viewport_top - clamped_scroll;

    let mut screen = Screen {
        cells: Vec::new(),
        headings: Vec::new(),
        pages,
        viewport: Some((viewport_top, viewport_bottom)),
        content_height,
    };

    let heading = |doc_top: f32| area(m.pad + 4.0, origin_y + doc_top, inner - 8.0, m.header_h);
    let cell = |index: usize, doc_top: f32| {
        area(
            m.pad + (index % columns) as f32 * cell_w,
            origin_y + doc_top + (index / columns) as f32 * m.cell_h,
            cell_w,
            m.cell_h,
        )
    };

    // Fixed top search bar.
    screen
        .cells
        .push((Slot::Search, area(m.pad, m.top, inner, m.search_h)));

    if showing_all_apps {
        if apps > 0 {
            screen.headings.push((Heading::AllApps, heading(0.0)));
            let grid_top = m.header_h;
            screen
                .cells
                .extend((0..apps).map(|i| (Slot::App(i), cell(i, grid_top))));
        }
    } else {
        if pinned > 0 {
            screen
                .headings
                .push((Heading::Pinned, heading(pinned_start)));
            let grid_top = pinned_start + m.header_h;
            screen
                .cells
                .extend((0..pinned).map(|i| (Slot::Pinned(i), cell(i, grid_top))));
        }
        if rec_shown > 0 {
            screen
                .headings
                .push((Heading::Recommended, heading(rec_start)));
            let rec_top = rec_start + m.header_h;
            let wide = inner / PANEL_REC_COLS as f32;
            screen.cells.extend((0..rec_shown).map(|i| {
                let place = area(
                    m.pad + (i % PANEL_REC_COLS) as f32 * wide,
                    origin_y + rec_top + (i / PANEL_REC_COLS) as f32 * m.rec_h,
                    wide,
                    m.rec_h,
                );
                (Slot::Recommended(i), place)
            }));
        }
    }

    // Fixed footer: User on the left, 2 tab dots in the center, Power on the right.
    let dot = 22.0;
    let dots = if screen.pages > 1 { screen.pages } else { 0 };
    let dots_from = (width - dots as f32 * dot) / 2.0;
    let dot_y = footer_top + (m.footer_h - dot) / 2.0;
    screen.cells.extend((0..dots).map(|i| {
        let place = area(dots_from + i as f32 * dot, dot_y, dot, dot);
        (Slot::Page(i), place)
    }));

    let footer_btn = (m.footer_h - 10.0).clamp(36.0, FOOTER);
    let footer_y = footer_top + (m.footer_h - footer_btn) / 2.0;
    let user_max = if dots > 0 {
        (dots_from - m.pad - 12.0).max(footer_btn)
    } else {
        (width - 2.0 * m.pad - footer_btn - 12.0).max(footer_btn)
    };
    let user_w = user_max.min(240.0);
    screen
        .cells
        .push((Slot::User, area(m.pad, footer_y, user_w, footer_btn)));
    screen.cells.push((
        Slot::Power,
        area(width - m.pad - footer_btn, footer_y, footer_btn, footer_btn),
    ));
    screen
}

/// A small menu: the power choices, or what can be done with an item.
#[derive(Clone, Debug, PartialEq)]
pub struct Popup {
    pub items: Vec<Choice>,
    /// Where it was asked for; the menu opens above or below, inside the
    /// screen.
    pub at: (f32, f32),
    pub hovered: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Lock,
    Sleep,
    Hibernate,
    SignOut,
    Restart,
    UpdateAndRestart,
    ShutDown,
    UpdateAndShutDown,
    Pin(String),
    Unpin(String),
    Open(String),
    /// Holds the program's own path.
    RunAsAdmin(String),
    /// Holds the path to show in its folder.
    Reveal(String),
    CopyPath(String),
    Uninstall(Removal),
    Hide(String),
    Unhide(String),
    /// Whether hidden apps are listed for the time being.
    ShowHidden(bool),
    AccountSettings,
}

/// Whether `path` is something Windows can run with more rights.
pub fn is_runnable(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["exe", "bat", "cmd", "msi", "lnk"]
                .iter()
                .any(|known| e.eq_ignore_ascii_case(known))
        })
}

impl Choice {
    /// Whether unsaved work could be lost, so it takes a second click.
    pub fn confirms(&self) -> bool {
        matches!(
            self,
            Self::SignOut
                | Self::Restart
                | Self::UpdateAndRestart
                | Self::ShutDown
                | Self::UpdateAndShutDown
                | Self::Uninstall(Removal::Package { .. } | Removal::Program { .. })
        )
    }

    /// Whether this choice installs pending Windows Updates.
    pub fn installs_updates(&self) -> bool {
        matches!(self, Self::UpdateAndRestart | Self::UpdateAndShutDown)
    }
}

/// Builds the Start Menu power popup items matching native Windows 11 order
/// and pending-update states (normal, optional update, or mandatory update).
pub fn power_menu_items(options: PowerOptions) -> Vec<Choice> {
    let mut items = vec![Choice::Lock, Choice::Sleep];
    if options.show_hibernate {
        items.push(Choice::Hibernate);
    }
    items.push(Choice::SignOut);
    if options.show_update_and_shut_down {
        items.push(Choice::UpdateAndShutDown);
    }
    if options.show_shut_down {
        items.push(Choice::ShutDown);
    }
    if options.show_update_and_restart {
        items.push(Choice::UpdateAndRestart);
    }
    if options.show_restart {
        items.push(Choice::Restart);
    }
    items
}

impl Popup {
    pub fn area(&self, width: f32, height: f32) -> Area {
        let tall = self.items.len() as f32 * POPUP_ROW + 2.0 * POPUP_PADDING;
        let (x, y) = self.at;
        let top = if y + tall > height - 8.0 { y - tall } else { y };
        Area {
            left: x.min(width - POPUP_WIDTH - 24.0).max(8.0),
            top: top.max(8.0),
            width: POPUP_WIDTH,
            height: tall,
        }
    }

    pub fn row(&self, index: usize, width: f32, height: f32) -> Area {
        let area = self.area(width, height);
        Area {
            left: area.left + POPUP_PADDING,
            top: area.top + POPUP_PADDING + index as f32 * POPUP_ROW,
            width: area.width - 2.0 * POPUP_PADDING,
            height: POPUP_ROW,
        }
    }

    pub fn item_at(&self, x: f32, y: f32, width: f32, height: f32) -> Option<usize> {
        (0..self.items.len()).find(|&i| self.row(i, width, height).contains(x, y))
    }
}

/// Every app, by name, without the uninstallers that clutter the list.
pub fn all_apps<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> Vec<Entry> {
    let mut apps: Vec<Entry> = entries
        .into_iter()
        .filter(|e| e.kind == Kind::App && !e.name.to_lowercase().contains("uninstall"))
        .cloned()
        .collect();
    apps.sort_by_key(|e| e.name.to_lowercase());
    apps.dedup_by(|a, b| a.target.eq_ignore_ascii_case(&b.target));
    apps
}

/// The pinned apps, kept as one target per line.
pub struct Pins {
    path: PathBuf,
    /// `None` until the user pins or unpins something.
    chosen: Option<Vec<String>>,
}

impl Pins {
    pub fn load(path: PathBuf) -> Self {
        let chosen = std::fs::read_to_string(&path)
            .ok()
            .map(|text| text.lines().map(str::to_string).collect());
        Self { path, chosen }
    }

    /// The pinned apps among `apps`. Before the user has chosen any, they are
    /// those named by `suggested`, which holds app ids or paths, or the names
    /// Start shows for shortcuts without an id.
    pub fn entries(&self, apps: &[Entry], suggested: &[String]) -> Vec<Entry> {
        let wanted = self.chosen.as_deref().unwrap_or(suggested);
        let mut found: Vec<Entry> = wanted
            .iter()
            .filter_map(|pin| {
                let by = |same: &dyn Fn(&Entry) -> bool| apps.iter().find(|app| same(app));
                by(&|app| {
                    let id = app.target.strip_prefix("shell:AppsFolder\\");
                    app.target.eq_ignore_ascii_case(pin)
                        || id.is_some_and(|id| id.eq_ignore_ascii_case(pin))
                })
                .or_else(|| by(&|app| app.name.to_lowercase() == pin.to_lowercase()))
            })
            .cloned()
            .collect();
        let mut seen = std::collections::HashSet::new();
        found.retain(|app| seen.insert(app.target.to_lowercase()));
        found
    }

    /// Pins or unpins `target`, starting from what is on screen.
    pub fn set(&mut self, shown: &[Entry], target: &str, pinned: bool) {
        let mut chosen = self
            .chosen
            .take()
            .unwrap_or_else(|| shown.iter().map(|e| e.target.clone()).collect());
        chosen.retain(|t| !t.eq_ignore_ascii_case(target));
        if pinned {
            // First, so that a newly pinned app is always in view.
            chosen.insert(0, target.to_string());
        }
        // Losing the pins is harmless, so a failed write is ignored.
        let _ = std::fs::write(&self.path, chosen.join("\n"));
        self.chosen = Some(chosen);
    }
}

/// The apps left out of the launcher, kept as one target per line.
pub struct Hidden {
    path: PathBuf,
    targets: Vec<String>,
}

impl Hidden {
    pub fn load(path: PathBuf) -> Self {
        let targets = std::fs::read_to_string(&path)
            .map(|text| text.lines().map(str::to_string).collect())
            .unwrap_or_default();
        Self { path, targets }
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn contains(&self, target: &str) -> bool {
        self.targets.iter().any(|t| t.eq_ignore_ascii_case(target))
    }

    pub fn set(&mut self, target: &str, hidden: bool) {
        self.targets.retain(|t| !t.eq_ignore_ascii_case(target));
        if hidden {
            self.targets.push(target.to_string());
        }
        // Losing this only brings the app back.
        let _ = std::fs::write(&self.path, self.targets.join("\n"));
    }
}

fn is_install_noise(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "uninstall",
        "desinstalar",
        "readme",
        "léeme",
        "manual",
        "license",
        "licencia",
        "website",
        "documentation",
        "release notes",
        "help",
        "ayuda",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

fn scan_start_menu_dir(
    dir: &Path,
    depth: u8,
    out: &mut Vec<(std::time::SystemTime, String, String)>,
) {
    if depth > 3 {
        return;
    }
    let Ok(listing) = std::fs::read_dir(dir) else {
        return;
    };
    for item in listing.flatten() {
        let path = item.path();
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if meta.is_dir() {
            scan_start_menu_dir(&path, depth + 1, out);
            continue;
        }
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".lnk").or_else(|| n.strip_suffix(".LNK")))
        else {
            continue;
        };
        let trimmed = name.trim();
        if trimmed.is_empty() || is_install_noise(trimmed) {
            continue;
        }
        let created = meta.created().ok();
        let modified = meta.modified().ok();
        let when = match (created, modified) {
            (Some(c), Some(m)) => c.max(m),
            (Some(c), None) => c,
            (None, Some(m)) => m,
            (None, None) => continue,
        };
        out.push((
            when,
            trimmed.to_owned(),
            path.to_string_lossy().into_owned(),
        ));
    }
}

/// Recently installed apps (newest first), discovered from the user and
/// system Start Menu `Programs` folders on Windows 10 and Windows 11.
/// Resolves shortcuts, so it runs on a thread with COM initialized.
pub fn recently_installed_apps(limit: usize) -> Vec<Entry> {
    let mut roots = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        roots.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        roots.push(PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    let mut links = Vec::new();
    for root in roots {
        scan_start_menu_dir(&root, 0, &mut links);
    }
    links.sort_by_key(|link| std::cmp::Reverse(link.0));
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::with_capacity(limit);
    for (_, name, path) in links {
        if result.len() >= limit {
            break;
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            continue;
        }
        if crate::shell::file_behind(&path).is_some() {
            result.push(Entry::new(Kind::App, name, path));
        }
    }
    result
}

/// The files opened lately, newest first, from Windows' own Recent folder.
/// Resolves shortcuts, so it runs on a thread with COM initialized.
#[allow(dead_code)]
pub fn recent_files(limit: usize) -> Vec<Entry> {
    let Some(folder) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    let folder = Path::new(&folder).join(r"Microsoft\Windows\Recent");
    let Ok(listing) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut links: Vec<_> = listing
        .filter_map(|item| {
            let item = item.ok()?;
            let path = item.path();
            let name = path.file_name()?.to_str()?.strip_suffix(".lnk")?;
            // Shortcuts to folders and pages have no file extension.
            Path::new(name).extension()?;
            let changed = item.metadata().ok()?.modified().ok()?;
            Some((
                changed,
                name.to_string(),
                path.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    links.sort_by_key(|link| std::cmp::Reverse(link.0));
    links
        .into_iter()
        // As Start, only files still there: programs also leave shortcuts
        // to pages and to their own links here.
        .filter(|(_, _, path)| crate::shell::file_behind(path).is_some())
        .take(limit)
        .map(|(_, name, path)| Entry::new(Kind::File, name, path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twelve_pins_take_two_rows_and_the_footer_stays_above_the_dock() {
        let overlap = |a: &Area, b: &Area| {
            a.left < b.left + b.width
                && b.left < a.left + a.width
                && a.top < b.top + b.height
                && b.top < a.top + a.height
        };
        for (width, height) in [(1920.0, 1080.0), (1280.0, 720.0), (800.0, 600.0)] {
            let laid = screen(width, height, 12, 6, 137, 0);
            let pins: Vec<&Area> = laid
                .cells
                .iter()
                .filter(|(slot, _)| matches!(slot, Slot::Pinned(_)))
                .map(|(_, area)| area)
                .collect();
            if height >= 860.0 {
                assert_eq!(pins.len(), 12);
                assert!(pins[11].top > pins[0].top, "a second row");
            } else {
                assert!(pins.iter().all(|pin| pin.top == pins[0].top), "one row");
            }
            let place = |wanted: Slot| {
                laid.cells
                    .iter()
                    .find(|(slot, _)| *slot == wanted)
                    .map(|(_, area)| *area)
            };
            let (Some(user), Some(power)) = (place(Slot::User), place(Slot::Power)) else {
                panic!("no footer");
            };
            for footer in [user, power] {
                // The dock takes the bottom of the screen, below the dots.
                assert!(
                    footer.top + footer.height <= height - BOTTOM + 44.0,
                    "{width}x{height}"
                );
                for (slot, area) in &laid.cells {
                    if !matches!(slot, Slot::User | Slot::Power) {
                        assert!(!overlap(&footer, area), "{slot:?} at {width}x{height}");
                    }
                }
            }
        }
    }

    #[test]
    fn every_app_gets_a_place_on_exactly_one_page() {
        for (width, height) in [(1920.0, 1080.0), (1280.0, 720.0), (800.0, 600.0)] {
            let pages = screen(width, height, 8, 6, 137, 0).pages;
            let mut seen = Vec::new();
            for page in 0..pages {
                let laid = screen(width, height, 8, 6, 137, page);
                for (slot, area) in laid.cells {
                    assert!(area.left >= 0.0 && area.left + area.width <= width);
                    if let Slot::App(i) = slot {
                        seen.push(i);
                    }
                }
            }
            assert_eq!(seen, (0..137).collect::<Vec<_>>(), "{width}x{height}");
        }
    }

    #[test]
    fn panel_has_two_tabs_with_all_apps_scrollable_on_second_tab() {
        for (width, height) in [(PANEL_WIDTH, PANEL_HEIGHT), (546.0, 488.0), (460.0, 420.0)] {
            // Tab 0: Pinned + Recommended only.
            let tab0 = panel_screen(width, height, 18, 6, 85, 0, 0.0);
            assert_eq!(tab0.pages, 2, "panel must have exactly 2 tabs");
            assert!(tab0.cells.iter().any(|(s, _)| matches!(s, Slot::Pinned(_))));
            assert!(
                tab0.cells
                    .iter()
                    .any(|(s, _)| matches!(s, Slot::Recommended(_)))
            );
            assert!(!tab0.cells.iter().any(|(s, _)| matches!(s, Slot::App(_))));

            // Tab 1: All installed apps in one single scrollable view.
            let tab1 = panel_screen(width, height, 18, 6, 85, 1, 0.0);
            assert_eq!(tab1.pages, 2);
            assert!(tab1.viewport.is_some());
            assert!(tab1.max_scroll() > 0.0);
            let mut seen = Vec::new();
            for (slot, area) in &tab1.cells {
                assert!(area.left >= 0.0 && area.left + area.width <= width + 0.5);
                if let Slot::App(i) = *slot {
                    seen.push(i);
                }
            }
            assert_eq!(seen, (0..85).collect::<Vec<_>>(), "{width}x{height}");
        }
    }

    #[test]
    fn panel_dimensions_keep_2k_and_scale_1366x768() {
        // 2560x1440 (2K) keeps full 640x660.
        assert_eq!(
            panel_dimensions(2560.0, 1410.0, 2536.0, 1290.0),
            (PANEL_WIDTH, PANEL_HEIGHT)
        );
        // 1366x768 scales proportionally so it stays balanced above the dock.
        let (w, h) = panel_dimensions(1366.0, 738.0, 1342.0, 624.0);
        assert!((480.0..=560.0).contains(&w), "1366x768 width={w}");
        assert!((440.0..=520.0).contains(&h), "1366x768 height={h}");
    }

    #[test]
    fn power_menu_items_reflect_native_update_states() {
        let normal = power_menu_items(PowerOptions::default());
        assert_eq!(
            normal,
            vec![
                Choice::Lock,
                Choice::Sleep,
                Choice::SignOut,
                Choice::ShutDown,
                Choice::Restart,
            ]
        );

        let optional = power_menu_items(PowerOptions {
            show_hibernate: true,
            show_restart: true,
            show_update_and_restart: true,
            show_shut_down: true,
            show_update_and_shut_down: true,
        });
        assert_eq!(
            optional,
            vec![
                Choice::Lock,
                Choice::Sleep,
                Choice::Hibernate,
                Choice::SignOut,
                Choice::UpdateAndShutDown,
                Choice::ShutDown,
                Choice::UpdateAndRestart,
                Choice::Restart,
            ]
        );

        let mandatory = power_menu_items(PowerOptions {
            show_hibernate: false,
            show_restart: false,
            show_update_and_restart: true,
            show_shut_down: false,
            show_update_and_shut_down: true,
        });
        assert_eq!(
            mandatory,
            vec![
                Choice::Lock,
                Choice::Sleep,
                Choice::SignOut,
                Choice::UpdateAndShutDown,
                Choice::UpdateAndRestart,
            ]
        );
    }

    #[test]
    fn arrows_move_between_neighbours() {
        let laid = screen(1920.0, 1080.0, 8, 6, 40, 0);
        let first = laid.neighbour(None, 1, 0);
        assert_eq!(first, Some(Slot::Pinned(0)));
        assert_eq!(laid.neighbour(first, 1, 0), Some(Slot::Pinned(1)));
        assert_eq!(laid.neighbour(first, -1, 0), first);
        assert_eq!(laid.neighbour(first, 0, 1), Some(Slot::Recommended(0)));
    }

    #[test]
    fn pins_follow_the_suggestions_until_chosen() {
        let apps = [
            Entry::new(Kind::App, "A", "shell:AppsFolder\\a"),
            Entry::new(Kind::App, "B", "shell:AppsFolder\\b"),
        ];
        let path = std::env::temp_dir().join(format!("muelle-pins-{}", std::process::id()));
        let mut pins = Pins::load(path.clone());
        let shown = pins.entries(&apps, &["B".into(), "missing".into()]);
        assert_eq!(shown.len(), 1);
        pins.set(&shown, &apps[0].target, true);
        let names: Vec<String> = Pins::load(path.clone())
            .entries(&apps, &[])
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["A", "B"]);
        let _ = std::fs::remove_file(path);
    }
}
