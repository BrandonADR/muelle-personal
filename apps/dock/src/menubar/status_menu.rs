//! The speaker's and the battery's menus: where the sound goes, and the
//! power mode, as macOS's menu bar offers them. The taskbar's own flyouts
//! for both are hidden with the taskbar.

use windows::Win32::Foundation::POINT;

use super::{Action, HEIGHT, MenuBar};

/// A status icon with a menu of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusMenu {
    /// The output and input devices.
    Sound,
    /// The power mode.
    Power,
}

impl MenuBar {
    /// The status icon with a menu under `x`, `y` on the bar, and where its
    /// menu hangs: centred under the icon, below the bar.
    pub fn status_menu_at(&self, x: f32, y: f32) -> Option<(StatusMenu, POINT)> {
        if y < 0.0 || y >= HEIGHT * self.look.as_ref().map_or(1.0, |look| look.scale) {
            return None;
        }
        self.zones
            .iter()
            .find(|(left, right, _)| x >= *left && x < *right)
            .and_then(|(left, right, action)| {
                let menu = match action {
                    Action::Sound => StatusMenu::Sound,
                    Action::Power => StatusMenu::Power,
                    _ => return None,
                };
                Some((
                    menu,
                    POINT {
                        x: self.bounds.left + ((left + right) * 0.5) as i32,
                        y: self.bounds.bottom + 6,
                    },
                ))
            })
    }

    /// Returns `(view, monitor_screen, scale)` when `(x, y)` hits the Control
    /// Center, Wi-Fi, or Bluetooth icon on this menu bar.
    pub fn control_center_hit(
        &self,
        x: f32,
        y: f32,
    ) -> Option<(
        crate::control_center::PanelView,
        windows::Win32::Foundation::RECT,
        f32,
    )> {
        let scale = self.look.as_ref().map_or(1.0, |look| look.scale);
        if y < 0.0 || y >= HEIGHT * scale {
            return None;
        }
        let view = self
            .zones
            .iter()
            .find(|(left, right, _)| x >= *left && x < *right)
            .and_then(|(_, _, action)| match action {
                Action::QuickSettings => Some(crate::control_center::PanelView::Main),
                Action::Network => Some(crate::control_center::PanelView::Wifi),
                Action::Bluetooth => Some(crate::control_center::PanelView::Bluetooth),
                _ => None,
            })?;
        let probe = POINT {
            x: self.bounds.left + 8,
            y: self.bounds.top + 8,
        };
        let screen = muelle_shell::system::monitor_at(probe).map_or(self.bounds, |m| m.screen);
        Some((view, screen, scale))
    }

    /// Returns `(monitor_screen, scale)` when `(x, y)` hits the Notifications
    /// bell or the Clock/Date (when no custom clock target app is configured).
    pub fn notification_center_hit(
        &self,
        x: f32,
        y: f32,
    ) -> Option<(windows::Win32::Foundation::RECT, f32)> {
        let scale = self.look.as_ref().map_or(1.0, |look| look.scale);
        if y < 0.0 || y >= HEIGHT * scale {
            return None;
        }
        let hit = self.zones.iter().any(|(left, right, action)| {
            x >= *left
                && x < *right
                && match action {
                    Action::Notifications => true,
                    Action::Clock => self.clock_target.is_none(),
                    _ => false,
                }
        });
        if !hit {
            return None;
        }
        let probe = POINT {
            x: self.bounds.left + 8,
            y: self.bounds.top + 8,
        };
        let screen = muelle_shell::system::monitor_at(probe).map_or(self.bounds, |m| m.screen);
        Some((screen, scale))
    }

    /// Returns `(anchor_below_button, monitor_screen, scale)` when `(x, y)` hits
    /// the hidden-icons chevron (`<` / `^`) on this menu bar.
    pub fn hidden_icons_panel_hit(
        &self,
        x: f32,
        y: f32,
    ) -> Option<(POINT, windows::Win32::Foundation::RECT, f32)> {
        let scale = self.look.as_ref().map_or(1.0, |look| look.scale);
        if y < 0.0 || y >= HEIGHT * scale {
            return None;
        }
        let (left, right, _) = self.zones.iter().find(|(left, right, action)| {
            x >= *left && x < *right && matches!(action, Action::HiddenIcons)
        })?;
        let anchor = POINT {
            x: self.bounds.left + ((left + right) * 0.5).round() as i32,
            y: self.bounds.bottom + (6.0 * scale).round() as i32,
        };
        let probe = POINT {
            x: self.bounds.left + 8,
            y: self.bounds.top + 8,
        };
        let screen = muelle_shell::system::monitor_at(probe).map_or(self.bounds, |m| m.screen);
        Some((anchor, screen, scale))
    }
}
