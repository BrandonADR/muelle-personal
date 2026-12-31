//! Context menus and deferred shell actions, always outside the App borrow.

use std::{sync::atomic::Ordering, thread};

use anyhow::Result;
use muelle_config::{FolderSort, FolderView};
use muelle_core::{layout::Rect, magnify::magnify};
use muelle_shell::{end_task::PreparedEndTask, folder, jumplist, launcher, pins, tracker};
use windows::Win32::Foundation::{HWND, POINT};

use crate::{
    folder_menu,
    menu::{self, MenuItem},
    menubar::IslandSection,
    shell_work::{self, Action as ShellAction, SettingsPage},
    strings::{self, text},
};

use super::{
    App, CMD_ADD_FOLDER, CMD_ADD_SEPARATOR, CMD_CLOSE_WINDOW, CMD_EMPTY_BIN, CMD_END_TASK,
    CMD_FOLDER_SORT_ADDED, CMD_FOLDER_SORT_KIND, CMD_FOLDER_SORT_MODIFIED, CMD_FOLDER_SORT_NAME,
    CMD_FOLDER_VIEW_FAN, CMD_FOLDER_VIEW_GRID, CMD_FOLDER_VIEW_LIST, CMD_FORGET_RECENT,
    CMD_HIDE_FIXED, CMD_ICON_COLOR, CMD_JUMP, CMD_OPEN, CMD_PINNED_FOLDER_REMOVE, CMD_QUIT_APP,
    CMD_QUIT_DOCK, CMD_REMOVE_FOLDER, CMD_REMOVE_SEPARATOR, CMD_REVEAL, CMD_RUN_AS_ADMIN,
    CMD_SETTINGS, CMD_TASK_MANAGER, CMD_TOGGLE_HIDING, CMD_TOGGLE_PIN, CMD_UNGROUP, CMD_WINDOW,
    CMD_WINDOWS_SETTINGS, MAIN_WINDOW, MENU_TITLE_CHARS, MENU_WINDOWS, MenuRequest, MenuTarget,
    Outside, Role, Stage,
    events::menu_bar_refresh,
    icon_tiles,
    lifecycle::{main_window, request_quit},
    preferences::{
        explorer_id, fixed_item_preference, forget_shortcuts_folder, hide_fixed_item, save_settings,
    },
    shorten, system_menu, window_of, with_app, with_app_then,
};

pub(super) fn run_outside(outside: Outside) {
    let submit = |action| {
        let result = shell_work::dispatch(action);
        if let Err(error) = result {
            eprintln!("muelle: operación no iniciada: {error:#}");
            shell_work::notify_not_started();
        }
    };
    match outside {
        Outside::Open(id) => submit(ShellAction::Open { id }),
        Outside::OpenStart(Some(anchor)) => launcher::open_start_menu_from(anchor),
        Outside::OpenStart(None) => launcher::open_start_menu(),
        Outside::OpenLaunchpad => crate::search_worker::open_launchpad(),
        Outside::Activate(windows) => launcher::activate(&windows),
        Outside::Minimize(windows) => launcher::minimize(&windows),
        Outside::Reveal(path) => submit(ShellAction::Reveal { path }),
        Outside::OpenWith(app, files) => submit(ShellAction::OpenWith { app, files }),
        Outside::Recycle(files) => submit(ShellAction::Recycle { files }),
        Outside::Transfer {
            folder,
            files: paths,
            copy,
        } => submit(ShellAction::Transfer {
            files: paths,
            folder,
            copy,
        }),
        Outside::EmptyBin => submit(ShellAction::EmptyBin),
        Outside::QuitDock => request_quit(),
        Outside::OpenAsAdmin(id) => submit(ShellAction::OpenAsAdmin { id }),
        Outside::UnpinFromTaskbar(id) => submit(ShellAction::Unpin { id }),
        Outside::OpenJump { target, program } => submit(ShellAction::OpenJump { target, program }),
        Outside::OpenSettings { page, point } => submit(ShellAction::Settings {
            page,
            point: (point.x, point.y),
        }),
        Outside::InputMenu { gfx, anchor, look } => {
            use muelle_shell::keyboard;
            let context = keyboard::Context::current();
            let layouts = keyboard::layouts(strings::text().keyboard);
            const SETTINGS: u32 = u32::MAX;
            // One "language: mode" choice per IME mode, so the choice says
            // both what is typed and in which language; other layouts list
            // their name alone.
            let current_mode = context.and_then(|context| context.ime_mode());
            let mut choices = Vec::new();
            let mut items: Vec<MenuItem> = Vec::new();
            for layout in &layouts {
                let name = layout.name.replace('&', "&&");
                use keyboard::ImeMode;
                let modes: &[Option<ImeMode>] =
                    if keyboard::ime_glyph(layout.handle, ImeMode::Katakana) == Some("カ") {
                        // Japanese: hiragana, katakana, direct.
                        &[
                            Some(ImeMode::Native),
                            Some(ImeMode::Katakana),
                            Some(ImeMode::Direct),
                        ]
                    } else if keyboard::ime_glyph(layout.handle, ImeMode::Direct).is_some() {
                        &[Some(ImeMode::Native), Some(ImeMode::Direct)]
                    } else {
                        &[None]
                    };
                for &mode in modes {
                    let active = context.is_some_and(|context| context.layout == layout.handle);
                    let (label, checked) = match mode {
                        Some(mode) => {
                            // The checked choice shows the exact mode,
                            // width included ("ｶ", "Ａ").
                            let current =
                                current_mode.filter(|current| active && current.choice() == mode);
                            let glyph = keyboard::ime_glyph(layout.handle, current.unwrap_or(mode))
                                .unwrap_or("");
                            (format!("{name}: {glyph}"), current.is_some())
                        }
                        None => (name.clone(), active),
                    };
                    choices.push((layout.handle, mode));
                    items.push(MenuItem::Action {
                        command: choices.len() as u32,
                        label,
                        checked,
                        enabled: context.is_some(),
                        icon: None,
                    });
                }
            }
            if !items.is_empty() {
                items.push(MenuItem::Separator);
            }
            items.push(MenuItem::action(
                SETTINGS,
                strings::text().keyboard_settings,
            ));
            let owner = main_window();
            with_app("abrir selector de teclado", |app| {
                app.menu_open = true;
                app.suspend_companion();
                Ok(())
            });
            let chosen = menu::show_below(&gfx, owner, &items, anchor, look);
            with_app("cerrar selector de teclado", App::after_menu);
            if chosen == Some(SETTINGS) {
                submit(ShellAction::Open {
                    id: "ms-settings:regionlanguage".into(),
                });
            } else if let (Some(context), Some(&(layout, mode))) = (
                context,
                chosen
                    .and_then(|command| command.checked_sub(1))
                    .and_then(|index| choices.get(index as usize)),
            ) && let Err(error) = context.choose(layout, mode)
            {
                muelle_shell::log::line(&format!("cambiar teclado: {error}"));
                shell_work::notify_not_started();
            }
            menu_bar_refresh();
        }
        Outside::StatusMenu {
            gfx,
            anchor,
            look,
            kind,
        } => {
            super::status_menus::show(&gfx, anchor, look, kind);
            menu_bar_refresh();
        }
        Outside::IslandMenu {
            gfx,
            anchor,
            look,
            section,
        } => {
            const HIDE: u32 = 1;
            const SETTINGS: u32 = 2;
            let text = strings::text();
            let items = [
                MenuItem::action(
                    HIDE,
                    match section {
                        IslandSection::Player => text.island_hide_player,
                        IslandSection::Usage => text.island_hide_usage,
                    },
                ),
                MenuItem::Separator,
                MenuItem::action(SETTINGS, text.island_settings),
            ];
            with_app("abrir menú de la isla", |app| {
                app.menu_open = true;
                app.suspend_companion();
                Ok(())
            });
            let chosen = menu::show_below(&gfx, main_window(), &items, anchor, look);
            with_app("cerrar menú de la isla", App::after_menu);
            match chosen {
                Some(HIDE) => with_app("ocultar parte de la isla", |app| {
                    app.hide_island_section(section)
                }),
                Some(SETTINGS) => submit(ShellAction::Settings {
                    page: SettingsPage::Island,
                    point: (anchor.x, anchor.y),
                }),
                _ => {}
            }
            menu_bar_refresh();
        }
        Outside::EndTask(target) => {
            // Captured kernel handles are Send; no HWND or PID is resolved
            // again after the menu. Never wait on an unresponsive UI thread.
            let started = thread::Builder::new()
                .name("muelle-end-task".into())
                .spawn(move || {
                    if let Err(error) = target.terminate() {
                        muelle_shell::log::line(&format!("finalizar tarea: {error}"));
                        shell_work::notify_end_task_failed();
                    }
                });
            if started.is_err() {
                shell_work::notify_end_task_failed();
            }
        }
        Outside::SystemMenu(request) => {
            let next = system_menu::show(request, main_window());
            with_app("menú del sistema cerrado", App::system_menu_closed);
            if let Some(next) = next {
                run_outside(next);
            }
        }
        Outside::Menu(request) => {
            let owner = HWND(MAIN_WINDOW.load(Ordering::Relaxed) as *mut _);
            with_app("abrir menú", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen = menu::show(
                &request.gfx,
                owner,
                &request.items,
                request.anchor,
                request.look,
                request.placement,
            );
            with_app("menú cerrado", App::after_menu);
            if let Some(command) = chosen {
                with_app_then("orden del menú", |app| {
                    app.on_command(request.target, command, request.anchor)
                });
            }
        }
        Outside::FolderMenu {
            folder,
            sort,
            anchor,
            placement,
            dark,
        } => {
            with_app("abrir carpeta de accesos directos", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen =
                folder_menu::show_sorted(main_window(), &folder, sort, anchor, dark, placement);
            with_app("menú cerrado", App::after_menu);
            if let Some(path) = chosen {
                submit(ShellAction::Open { id: path });
            }
        }
        Outside::PickPinnedFolder => {
            with_app("elegir carpeta para el dock", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen = folder::pick(main_window().0 as isize, None);
            with_app("selector de carpeta cerrado", |app| {
                app.after_menu()?;
                if let Some(path) = chosen {
                    app.pin_folder(path)?;
                }
                Ok(())
            });
        }
        Outside::PickIconColor { id, initial } => {
            with_app("elegir color del icono", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen = icon_tiles::pick_color(main_window(), initial);
            with_app("color del icono elegido", |app| {
                app.after_menu()?;
                match chosen {
                    Some(color) => {
                        app.set_icon_plate(&id, Some(muelle_config::IconPlate::Color(color)))
                    }
                    None => Ok(()),
                }
            });
        }
        Outside::DragFile(path) => {
            if let Err(error) = folder::drag_file(&path) {
                muelle_shell::log::line(&format!("arrastrar archivo `{path}`: {error}"));
            }
        }
    }
}

impl App {
    /// What the Start button opens: Launchpad while it takes Start's place,
    /// as the Windows key does then; otherwise Windows' Start, beside the
    /// icon at `anchor` when there is one.
    pub(super) fn open_start(&self, anchor: Option<launcher::StartAnchor>) -> Outside {
        if self.config.search.launchpad() {
            Outside::OpenLaunchpad
        } else {
            Outside::OpenStart(anchor)
        }
    }

    /// Turns off the player or AI usage, as its switch in Settings does, and
    /// applies it as any change saved there. Settings keeps the switch to
    /// show it again.
    pub(super) fn hide_island_section(&mut self, section: IslandSection) -> Result<()> {
        let key = match section {
            IslandSection::Player => "menuBarMusic",
            IslandSection::Usage => "aiUsage",
        };
        let patch = serde_json::Map::from_iter([(key.to_owned(), serde_json::Value::Bool(false))]);
        let saved = muelle_config::update_preferences(&muelle_config::default_path(), patch)?;
        self.apply_saved_config(saved)
    }

    /// The shortcuts folder's menu, above its icon. The label hides while
    /// the menu is open, as for the context menu.
    pub(super) fn folder_menu(&mut self, folder: String) -> Result<Option<Outside>> {
        self.folder_menu_sorted(folder, FolderSort::Name)
    }

    pub(super) fn folder_menu_sorted(
        &mut self,
        folder: String,
        sort: FolderSort,
    ) -> Result<Option<Outside>> {
        let Some(anchor) = self.hovered.and_then(|index| self.anchor_beside(index)) else {
            return Ok(None);
        };
        let placement = self
            .stage
            .as_ref()
            .map_or(menu::Placement::Above, Stage::menu_placement);
        self.close_preview();
        self.close_group_view();
        self.close_folder_stack();
        self.hovered = None;
        self.hovering = false;
        self.render()?;
        Ok(Some(Outside::FolderMenu {
            folder,
            sort,
            anchor,
            placement,
            dark: !crate::appearance::light(),
        }))
    }

    /// Where a menu for the icon at `index` opens: just off it, on the side
    /// away from the screen edge (see `Stage::menu_placement`).
    pub(super) fn anchor_beside(&self, index: usize) -> Option<POINT> {
        let stage = self.stage.as_ref()?;
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let rect = state.rects.get(index)?;
        let gap = (stage.gap / 2.0).round() as i32;
        Some(stage.beside(*rect, gap))
    }

    /// Where Start opens for the Start icon under the pointer.
    pub(super) fn start_anchor(&self) -> Option<launcher::StartAnchor> {
        let stage = self.stage.as_ref()?;
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let rect = state.rects.get(self.hovered?)?;
        Some(stage.start_anchor(*rect))
    }

    /// Takes a tap of the Windows key from Start, to open it on the display
    /// with the pointer, while Settings asks for that. Launchpad's own claim
    /// on the key (Settings → Search) comes first; off, the key is Windows'.
    pub(super) fn watch_win_key(&mut self) {
        if !self.config.start_on_pointer_display || self.config.search.launchpad() {
            self.win_key = None;
        } else if self.win_key.is_none() {
            self.win_key = muelle_shell::winkey::WinKey::watch(self.input, super::START_FROM_KEY);
        }
    }

    /// Enables or tears down the macOS-style volume & brightness HUD hooks.
    pub(super) fn sync_osd(&mut self) {
        let want_media_osd = self.config.osd;
        let want_caps_osd = self.config.osd_caps_lock;
        let want_any_osd = want_media_osd || want_caps_osd;
        muelle_shell::osd_keys::set_suppress_native_osd(want_media_osd);
        muelle_shell::osd_keys::set_suppress_oem_osd(want_any_osd);
        muelle_shell::osd_keys::set_intercept_volume_keys(want_media_osd);
        muelle_shell::osd_keys::set_watch_caps_lock(want_caps_osd);

        if want_any_osd {
            if self.osd_keys.is_none() {
                self.osd_keys = muelle_shell::osd_keys::OsdKeys::new(
                    self.input.0 as isize,
                    super::OSD_VOLUME_KEY,
                );
            }
        } else {
            self.osd_keys = None;
            self.osd = None;
        }

        if want_media_osd {
            if self.brightness_watch.is_none() {
                self.brightness_watch = muelle_shell::brightness::BrightnessWatch::new(
                    self.input.0 as isize,
                    super::OSD_BRIGHTNESS_CHANGED,
                );
            }
            if self.osd_audio.is_none() {
                let mut audio = muelle_shell::status::AudioWatch::new(
                    self.input.0 as isize,
                    super::OSD_AUDIO_CHANGED,
                );
                self.osd_last_volume = audio
                    .as_mut()
                    .and_then(muelle_shell::status::AudioWatch::volume);
                self.osd_audio = audio;
            }
        } else {
            self.brightness_watch = None;
            self.osd_audio = None;
            self.osd_last_volume = None;
        }
    }

    pub(super) fn on_osd_volume_key(&mut self, action: usize) -> Result<()> {
        if action == muelle_shell::osd_keys::CAPS_LOCK_ON
            || action == muelle_shell::osd_keys::CAPS_LOCK_OFF
        {
            if !self.config.osd_caps_lock {
                return Ok(());
            }
            let on = action == muelle_shell::osd_keys::CAPS_LOCK_ON;
            muelle_shell::osd_keys::arm_oem_osd_suppress(std::time::Duration::from_millis(3000));
            muelle_shell::osd_keys::hide_native_osd_scan();
            let _ = std::thread::spawn(|| {
                for delay_ms in [15u64, 30, 50, 80, 120, 180] {
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    muelle_shell::osd_keys::hide_native_osd_scan();
                }
            });
            return self.show_osd(crate::osd::OsdKind::CapsLock(on));
        }
        if !self.config.osd {
            return Ok(());
        }
        let volume = match action {
            muelle_shell::osd_keys::VOLUME_UP => muelle_shell::status::step_volume(1),
            muelle_shell::osd_keys::VOLUME_DOWN => muelle_shell::status::step_volume(-1),
            muelle_shell::osd_keys::VOLUME_MUTE => muelle_shell::status::toggle_mute_default(),
            _ => None,
        };
        if let Some(volume) = volume {
            self.osd_last_volume = Some(volume);
            self.show_osd(crate::osd::OsdKind::Volume(volume))?;
        }
        Ok(())
    }

    pub(super) fn on_osd_audio_changed(&mut self) -> Result<()> {
        if !self.config.osd {
            return Ok(());
        }
        let Some(volume) = self
            .osd_audio
            .as_mut()
            .and_then(muelle_shell::status::AudioWatch::volume)
        else {
            return Ok(());
        };
        if self.osd_last_volume == Some(volume) {
            return Ok(());
        }
        self.osd_last_volume = Some(volume);
        self.show_osd(crate::osd::OsdKind::Volume(volume))
    }

    pub(super) fn on_osd_brightness(&mut self, percent: u8) -> Result<()> {
        if !self.config.osd {
            return Ok(());
        }
        muelle_shell::osd_keys::arm_oem_osd_suppress(std::time::Duration::from_millis(3000));
        muelle_shell::osd_keys::hide_native_osd_scan();
        let _ = std::thread::spawn(|| {
            for delay_ms in [30u64, 60] {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                muelle_shell::osd_keys::hide_native_osd_scan();
            }
        });
        self.show_osd(crate::osd::OsdKind::Brightness(percent.min(100)))
    }

    fn show_osd(&mut self, kind: crate::osd::OsdKind) -> Result<()> {
        let mut point = POINT::default();
        // SAFETY: Reads the current cursor coordinates into a local struct.
        let cursor_monitor = unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point)
                .ok()
                .and_then(|()| muelle_shell::system::monitor_at(point))
        };
        let (screen, scale) = if let Some(m) = cursor_monitor {
            (m.screen, m.scale)
        } else if let Some(stage) = self.stage.as_ref() {
            (stage.key.screen, stage.scale)
        } else {
            return Ok(());
        };
        if self.osd.is_none() {
            self.osd = Some(crate::osd::Osd::new(&self.gfx)?);
        }
        if let Some(osd) = self.osd.as_mut() {
            osd.show(kind, &self.gfx, screen, scale)?;
        }
        Ok(())
    }

    pub(super) fn osd_begin_fade(&mut self) -> Result<()> {
        if let Some(osd) = self.osd.as_mut() {
            osd.begin_fade(&self.gfx);
        }
        Ok(())
    }

    pub(super) fn osd_finish_hide(&mut self) -> Result<()> {
        if let Some(osd) = self.osd.as_mut() {
            osd.hide();
        }
        Ok(())
    }

    pub(super) fn toggle_control_center(
        &mut self,
        view: crate::control_center::PanelView,
        monitor: windows::Win32::Foundation::RECT,
        scale: f32,
    ) -> Result<()> {
        if let Some(nc) = self.notification_center.as_mut() {
            nc.hide();
        }
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.hide();
        }
        if self.control_center.is_none() {
            self.control_center = Some(crate::control_center::ControlCenter::new(&self.gfx)?);
        }
        if let Some(cc) = self.control_center.as_mut() {
            cc.toggle(&self.gfx, view, monitor, scale)?;
        }
        Ok(())
    }

    pub(super) fn control_center_dismiss(&mut self) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.hide();
        }
        Ok(())
    }

    pub(super) fn control_center_escape(&mut self) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.on_escape(&self.gfx)?;
        }
        Ok(())
    }

    pub(super) fn control_center_char(&mut self, unit: u16) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.on_char(&self.gfx, unit)?;
        }
        Ok(())
    }

    pub(super) fn control_center_press(&mut self, x: f32, y: f32) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.on_press(&self.gfx, x, y)?;
        }
        Ok(())
    }

    pub(super) fn control_center_move(&mut self, x: f32, y: f32) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.on_move(&self.gfx, x, y)?;
        }
        Ok(())
    }

    pub(super) fn control_center_release(&mut self) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.on_release();
        }
        Ok(())
    }

    pub(super) fn control_center_refresh_async(
        &mut self,
        radio_bits: usize,
        bright_val: isize,
    ) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.apply_async_state(&self.gfx, radio_bits, bright_val)?;
        }
        Ok(())
    }

    pub(super) fn toggle_notification_center(
        &mut self,
        monitor: windows::Win32::Foundation::RECT,
        scale: f32,
    ) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.hide();
        }
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.hide();
        }
        if self.notification_center.is_none() {
            self.notification_center = Some(crate::notification_center::NotificationCenter::new(
                &self.gfx,
            )?);
        }
        if let Some(nc) = self.notification_center.as_mut() {
            nc.toggle(&self.gfx, monitor, scale)?;
        }
        Ok(())
    }

    pub(super) fn notification_center_dismiss(&mut self) -> Result<()> {
        if let Some(nc) = self.notification_center.as_mut() {
            nc.hide();
        }
        Ok(())
    }

    pub(super) fn notification_center_press(&mut self, x: f32, y: f32) -> Result<()> {
        if let Some(nc) = self.notification_center.as_mut() {
            nc.on_press(&self.gfx, x, y)?;
            let has_notifs = nc.has_visible_notifications();
            if let Some(bar) = self.menubar.as_mut() {
                let _ = bar.set_has_notifications(&self.gfx, has_notifs);
            }
        }
        Ok(())
    }

    pub(super) fn notification_center_scroll(&mut self, delta: i16) -> Result<()> {
        if let Some(nc) = self.notification_center.as_mut() {
            nc.on_scroll(&self.gfx, delta)?;
        }
        Ok(())
    }

    pub(super) fn notification_center_refresh_async(&mut self) -> Result<()> {
        if let Some(nc) = self.notification_center.as_mut() {
            nc.apply_async_notifications(&self.gfx)?;
            let has_notifs = nc.has_visible_notifications();
            if let Some(bar) = self.menubar.as_mut() {
                let _ = bar.set_has_notifications(&self.gfx, has_notifs);
            }
        }
        Ok(())
    }

    /// Starts or stops the background Windows toast watcher for the menu bar bell.
    pub(super) fn sync_notifications_watch(&mut self) {
        let wanted = !cfg!(test) && self.config.menu_bar && self.config.menu_bar_notifications;
        if wanted {
            if self.notifications_watch.is_none() {
                self.notifications_watch = muelle_shell::notifications::Watch::start(
                    self.input,
                    super::NOTIFICATIONS_CHANGED,
                );
            }
            if self.quiet.is_none() {
                self.quiet = Some(muelle_shell::quiet::Watch::start(
                    self.input.0 as isize,
                    super::QUIET_CHANGED,
                ));
            }
            let _ = self.notifications_changed();
            let _ = self.sync_quiet_bell();
        } else {
            self.notifications_watch = None;
            self.quiet = None;
            if let Some(bar) = self.menubar.as_mut() {
                let _ = bar.set_has_notifications(&self.gfx, false);
                let _ = bar.set_notifications_silenced(&self.gfx, false);
            }
        }
    }

    pub(super) fn sync_quiet_bell(&mut self) -> Result<()> {
        let silenced = self
            .quiet
            .as_ref()
            .is_some_and(muelle_shell::quiet::Watch::is_silenced);
        if let Some(bar) = self.menubar.as_mut() {
            bar.set_notifications_silenced(&self.gfx, silenced)?;
        }
        Ok(())
    }

    /// Recomputes whether unread Windows toast notifications exist and updates
    /// the top-right bell indicator (and open Notification Center if visible).
    pub(super) fn notifications_changed(&mut self) -> Result<()> {
        let Some(watch) = &self.notifications_watch else {
            return Ok(());
        };
        let toasts = watch.toasts();
        let has_notifs = if let Some(nc) = &self.notification_center {
            let (cleared_before, dismissed) = nc.filter_state();
            crate::notification_center::has_unread_toasts(&toasts, cleared_before, dismissed)
        } else {
            let (cleared_before, dismissed) = crate::notification_center::load_persisted_state();
            crate::notification_center::has_unread_toasts(&toasts, cleared_before, &dismissed)
        };
        if let Some(bar) = self.menubar.as_mut() {
            bar.set_has_notifications(&self.gfx, has_notifs)?;
        }
        if let Some(nc) = &self.notification_center {
            nc.refresh_if_visible();
        }
        Ok(())
    }

    pub(super) fn toggle_tray_panel(
        &mut self,
        anchor: POINT,
        monitor: windows::Win32::Foundation::RECT,
        scale: f32,
    ) -> Result<()> {
        if let Some(cc) = self.control_center.as_mut() {
            cc.hide();
        }
        if let Some(nc) = self.notification_center.as_mut() {
            nc.hide();
        }
        if self.tray_panel.is_none() {
            self.tray_panel = Some(crate::tray_panel::TrayPanel::new(&self.gfx)?);
        }
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.toggle(&self.gfx, anchor, monitor, scale)?;
        }
        Ok(())
    }

    pub(super) fn tray_panel_deactivate(&mut self) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_deactivate();
        }
        Ok(())
    }

    pub(super) fn tray_panel_hover(&mut self, x: f32, y: f32) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_hover(&self.gfx, x, y)?;
        }
        Ok(())
    }

    pub(super) fn tray_panel_leave(&mut self) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_leave(&self.gfx)?;
        }
        Ok(())
    }

    pub(super) fn tray_panel_click(
        &mut self,
        x: f32,
        y: f32,
        click: muelle_shell::overflow_tray::TrayClick,
    ) {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_click(x, y, click);
        }
    }

    pub(super) fn tray_panel_ready(&mut self) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_ready(&self.gfx)?;
        }
        Ok(())
    }

    pub(super) fn check_low_battery(&mut self) -> Result<()> {
        if !self.config.low_battery_alert {
            if let Some(alert) = self.battery_alert.as_mut() {
                alert.hide();
            }
            return Ok(());
        }
        let action = self.battery_tracker.update(muelle_shell::system::battery());
        match action {
            crate::battery_alert::BatteryAlertAction::Show { percent, critical } => {
                if self.battery_alert.is_none() {
                    self.battery_alert = Some(crate::battery_alert::BatteryAlert::new(&self.gfx)?);
                }
                if let Some(primary) = muelle_shell::system::primary_monitor()
                    && let Some(alert) = self.battery_alert.as_mut()
                {
                    alert.show(&self.gfx, percent, critical, primary.screen, primary.scale)?;
                }
            }
            crate::battery_alert::BatteryAlertAction::Hide => {
                if let Some(alert) = self.battery_alert.as_mut() {
                    alert.hide();
                }
            }
            crate::battery_alert::BatteryAlertAction::NoChange => {}
        }
        Ok(())
    }

    pub(super) fn battery_alert_hover(&mut self, x: f32, y: f32) -> Result<()> {
        if let Some(alert) = self.battery_alert.as_mut() {
            alert.on_hover(&self.gfx, x, y)?;
        }
        Ok(())
    }

    pub(super) fn battery_alert_leave(&mut self) -> Result<()> {
        if let Some(alert) = self.battery_alert.as_mut() {
            alert.on_leave(&self.gfx)?;
        }
        Ok(())
    }

    pub(super) fn battery_alert_click(&mut self, x: f32, y: f32) {
        if let Some(alert) = self.battery_alert.as_mut()
            && alert.on_click(x, y)
        {
            self.battery_tracker.dismiss();
        }
    }

    pub(super) fn sync_shake_cursor(&mut self) {
        // Suspend the global WH_MOUSE_LL hook while a full-screen game/app runs
        // so high-polling gaming mice incur zero hook context switches and fast
        // camera flicks never trigger the cursor-locate overlay mid-game.
        if self.config.shake_to_locate && !self.fullscreen {
            let sensitivity = self.config.shake_to_locate_sensitivity;
            muelle_shell::shake_cursor::set_sensitivity(sensitivity);
            if self.shake_watch.is_none() {
                self.shake_watch = muelle_shell::shake_cursor::ShakeWatch::start(
                    self.input.0 as isize,
                    super::CURSOR_SHAKE,
                    sensitivity,
                );
            }
        } else {
            self.shake_watch = None;
            if self.fullscreen {
                if let Some(overlay) = self.cursor_locate.as_mut() {
                    overlay.hide();
                }
            } else {
                self.cursor_locate = None;
            }
        }
    }

    pub(super) fn sync_mac_cursor(&self) {
        if self.config.mac_cursor {
            let accent = muelle_shell::system::accent_color().unwrap_or([10, 132, 255]);
            muelle_shell::mac_cursor::apply(muelle_shell::mac_cursor::MacCursorOptions {
                size: self.config.mac_cursor_size,
                style: self.config.mac_cursor_style,
                shadow: self.config.mac_cursor_shadow,
                accent,
            });
        } else {
            muelle_shell::mac_cursor::restore();
        }
    }

    pub(super) fn cursor_locate_shake(&mut self) -> Result<()> {
        if !self.config.shake_to_locate || self.fullscreen {
            return Ok(());
        }
        if self.cursor_locate.is_none() {
            self.cursor_locate = Some(crate::cursor_locate::CursorLocate::new(&self.gfx)?);
        }
        if let Some(overlay) = self.cursor_locate.as_mut() {
            overlay.on_shake()?;
        }
        Ok(())
    }

    pub(super) fn cursor_locate_tick(&mut self) -> Result<()> {
        if let Some(overlay) = self.cursor_locate.as_mut() {
            overlay.tick()?;
        }
        Ok(())
    }

    pub(super) fn tray_panel_menu_tick(&mut self) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_menu_tick();
        }
        Ok(())
    }

    pub(super) fn tray_panel_refresh_tick(&mut self) -> Result<()> {
        if let Some(tp) = self.tray_panel.as_mut() {
            tp.on_refresh_tick();
        }
        Ok(())
    }

    /// Where Start opens for the Windows key: beside the Start icon of the
    /// dock on the pointer's display, or of the dock coming out there with
    /// Start, or else over that display's bottom edge.
    pub(super) fn pointer_start_anchor(&self) -> Option<launcher::StartAnchor> {
        let mut point = POINT::default();
        // SAFETY: Writes only the local point.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point).ok()? };
        let inside = |screen: &windows::Win32::Foundation::RECT| {
            (screen.left..screen.right).contains(&point.x)
                && (screen.top..screen.bottom).contains(&point.y)
        };
        let stages = self.stage.iter().chain(
            self.dock_mirrors
                .iter()
                .filter_map(|mirror| mirror.stage.as_ref()),
        );
        if let Some(anchor) = stages
            .filter(|stage| inside(&stage.key.screen))
            .find_map(rest_start_anchor)
        {
            return Some(anchor);
        }
        let monitor = muelle_shell::system::monitor_at(point)?;
        // The one auto-hiding dock comes out with Start on its display (see
        // `start_shown`): Start goes over where its Start icon will be.
        if self.config.dock_monitor.is_none()
            && !self.config.dock_all_displays
            && self.config.hides_automatically()
            && let Some(stage) = self.stage.as_ref()
            && let Some(anchor) = rest_start_anchor(stage)
        {
            return Some(anchor.moved(stage.key.screen, monitor.screen));
        }
        Some(launcher::StartAnchor {
            x: monitor.screen.left + (monitor.screen.right - monitor.screen.left) / 2,
            // The last row inside the display: its bottom edge is the next
            // display's, or none at all.
            y: monitor.work_bottom - 1,
            side: launcher::Side::Above,
        })
    }

    /// Middle click on an app opens another window of it, as on the Windows
    /// taskbar.
    pub(super) fn on_middle_click(&mut self) -> Result<Option<Outside>> {
        self.close_preview();
        self.close_group_view();
        self.close_folder_stack();
        if self.pointer_at_click()?.is_none() {
            return Ok(None);
        }
        let Some(entry) = self.hovered.and_then(|index| self.entries.get(index)) else {
            return Ok(None);
        };
        if entry.role == Role::Window {
            if let Some(id) = &entry.id
                && let Some(hwnd) = window_of(id)
            {
                muelle_shell::tracker::request_close_window(hwnd);
            }
            return Ok(None);
        }
        let (Some(id), Role::App) = (entry.id.clone(), entry.role) else {
            return Ok(None);
        };
        self.start_bounce(id.clone(), None);
        Ok(Some(Outside::Open(id)))
    }

    /// Right-click prepares the menu for the item under the cursor, or the dock
    /// menu when over empty space or a divider.
    pub(super) fn on_right_click(&mut self) -> Result<Option<Outside>> {
        if self.menu_open {
            return Ok(None);
        }
        self.close_preview();
        self.close_group_view();
        self.close_folder_stack();
        if self.pointer_at_click()?.is_none() {
            return Ok(None);
        }
        let Some(stage) = &self.stage else {
            return Ok(None);
        };
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let target_entry = self.hovered.and_then(|index| {
            let entry = self.entries.get(index)?;
            Some((entry.id.clone()?, entry.role, *state.rects.get(index)?))
        });
        let gap = (stage.gap / 2.0).round() as i32;
        let stage_placement = stage.menu_placement();

        let (target, items, anchor) = match target_entry {
            Some((id, role, rect)) => {
                let windows = self.windows_of(&id);
                let anchor = stage.beside(rect, gap);
                let (mut items, end_task, jump) = self.entry_menu(&id, role, &windows);
                if self.config.icon_tiles && icon_tiles::tiled(role) {
                    icon_tiles::add_item(&mut items);
                }
                (
                    MenuTarget::Entry {
                        id,
                        role,
                        windows,
                        end_task,
                        jump,
                    },
                    items,
                    anchor,
                )
            }
            None => {
                let anchor = stage.beside(
                    Rect {
                        x: self.cursor,
                        y: 0.0,
                        width: 0.0,
                        height: stage.layout.height,
                    },
                    gap,
                );
                let hiding = if self.config.hides_automatically() {
                    text().turn_hiding_off
                } else {
                    text().turn_hiding_on
                };
                let items = vec![
                    MenuItem::action(CMD_TOGGLE_HIDING, hiding),
                    MenuItem::Separator,
                    MenuItem::action(CMD_TASK_MANAGER, text().task_manager),
                    MenuItem::action(CMD_WINDOWS_SETTINGS, text().windows_settings),
                    MenuItem::Separator,
                    MenuItem::action(CMD_ADD_FOLDER, text().add_folder_to_dock),
                    MenuItem::action(CMD_SETTINGS, text().settings),
                    MenuItem::Separator,
                    MenuItem::action(CMD_QUIT_DOCK, text().quit_dock),
                ];
                (MenuTarget::Dock, items, anchor)
            }
        };

        Ok(Some(Outside::Menu(MenuRequest {
            gfx: self.gfx.clone(),
            target,
            items,
            anchor,
            placement: stage_placement,
            look: crate::appearance::current(),
        })))
    }

    /// Reads the jump list of the app under the pointer ahead of its menu.
    pub(super) fn aim_jump_list(&self) {
        let app = self
            .hovered
            .and_then(|index| self.entries.get(index))
            .filter(|entry| entry.role == Role::App && self.config.jump_lists)
            .and_then(|entry| entry.id.as_deref());
        match app {
            Some(id) => self.jump_lists.prepare(id, || self.windows_of(id)),
            None => self.jump_lists.forget_wanted(),
        }
    }

    /// The menu of a dock item, the app's prepared End Task and what its jump
    /// list entries open (see `CMD_JUMP`).
    pub(super) fn entry_menu(
        &self,
        id: &str,
        role: Role,
        windows: &[isize],
    ) -> (
        Vec<MenuItem>,
        Option<PreparedEndTask>,
        Vec<jumplist::Target>,
    ) {
        let is_file = !id.starts_with("shell:") && !id.starts_with("::");
        let t = text();
        let mut items = Vec::new();
        let mut jump = Vec::new();
        // An app that hid its window is still open, in the notification area. A
        // mere process of it says nothing: it may be working in the background.
        let hidden = if role == Role::App && self.windows_of_on(id, None).is_empty() {
            tracker::hidden_main_windows(id)
        } else {
            Vec::new()
        };
        let end_task = if role == Role::App && id != explorer_id() {
            let open = if hidden.is_empty() { windows } else { &hidden };
            PreparedEndTask::capture(id, open, &self.windows)
        } else {
            None
        };
        match role {
            Role::App => {
                // The app's jump list first, as on the taskbar.
                let groups = if self.config.jump_lists {
                    self.jump_lists.get(id, windows)
                } else {
                    Vec::new()
                };
                for group in groups {
                    items.push(MenuItem::Header(match group.section {
                        jumplist::Section::Pinned => t.jump_pinned.to_owned(),
                        jumplist::Section::Frequent => t.jump_frequent.to_owned(),
                        jumplist::Section::Recent => t.jump_recent.to_owned(),
                        jumplist::Section::Tasks => t.jump_tasks.to_owned(),
                        jumplist::Section::Custom(name) => shorten(&name, MENU_TITLE_CHARS),
                    }));
                    for entry in group.entries {
                        match entry {
                            jumplist::Entry::Item {
                                label,
                                target,
                                icon,
                            } => {
                                items.push(MenuItem::Action {
                                    command: CMD_JUMP + jump.len() as u32,
                                    label: shorten(&label, MENU_TITLE_CHARS).replace('&', "&&"),
                                    checked: false,
                                    enabled: true,
                                    icon,
                                });
                                jump.push(target);
                            }
                            jumplist::Entry::Separator => items.push(MenuItem::Separator),
                        }
                    }
                }
                if !items.is_empty() {
                    items.push(MenuItem::Separator);
                }
                let jump_rows = items.len();
                for (index, &hwnd) in windows.iter().take(MENU_WINDOWS).enumerate() {
                    let title = tracker::title(hwnd);
                    if !title.is_empty() {
                        items.push(MenuItem::action(
                            CMD_WINDOW + index as u32,
                            shorten(&title, MENU_TITLE_CHARS).replace('&', "&&"),
                        ));
                    }
                }
                if items.len() > jump_rows {
                    items.push(MenuItem::Separator);
                }
                let open = if windows.is_empty() {
                    t.open
                } else {
                    t.new_window
                };
                items.push(MenuItem::action(CMD_OPEN, open));
                if id != explorer_id() {
                    items.push(MenuItem::Action {
                        command: CMD_TOGGLE_PIN,
                        label: t.keep_in_dock.into(),
                        checked: self.roster.is_pinned(id),
                        enabled: true,
                        icon: None,
                    });
                }
                if self.roster.can_add_separator_after(id) {
                    items.push(MenuItem::action(CMD_ADD_SEPARATOR, t.add_separator));
                }
                // A recent app can be dismissed while recent apps stay on.
                if windows.is_empty() && self.roster.recent().iter().any(|recent| recent == id) {
                    items.push(MenuItem::action(CMD_FORGET_RECENT, t.remove_from_dock));
                }
                if is_file {
                    items.push(MenuItem::action(CMD_RUN_AS_ADMIN, t.run_as_admin));
                    items.push(MenuItem::action(CMD_REVEAL, t.show_in_explorer));
                }
                if !windows.is_empty() || !hidden.is_empty() {
                    items.push(MenuItem::Separator);
                    // Asked to close again, an app that hides its window
                    // would only hide it: that one can just be ended.
                    if !windows.is_empty() {
                        items.push(MenuItem::action(CMD_QUIT_APP, t.quit_app));
                    }
                    if id != explorer_id() {
                        items.push(MenuItem::Action {
                            command: CMD_END_TASK,
                            label: t.end_task.into(),
                            checked: false,
                            enabled: end_task.is_some(),
                            icon: None,
                        });
                    }
                }
            }
            Role::Group => {
                items.push(MenuItem::action(CMD_OPEN, t.open));
                items.push(MenuItem::Separator);
                if self.roster.can_add_separator_after(id) {
                    items.push(MenuItem::action(CMD_ADD_SEPARATOR, t.add_separator));
                }
                items.push(MenuItem::action(CMD_UNGROUP, t.ungroup));
            }
            Role::Separator => {
                items.push(MenuItem::action(CMD_REMOVE_SEPARATOR, t.remove_from_dock));
            }
            Role::Start => items.push(MenuItem::action(CMD_OPEN, t.open)),
            Role::Window => {
                items.push(MenuItem::action(CMD_OPEN, t.open));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action(CMD_CLOSE_WINDOW, t.close_window));
            }
            Role::Folder => {
                items.push(MenuItem::action(CMD_OPEN, t.open));
                items.push(MenuItem::action(CMD_REVEAL, t.show_in_explorer));
            }
            Role::PinnedFolder => {
                let current_sort = self
                    .pinned_folder(id)
                    .map_or(FolderSort::Name, |folder| folder.sort);
                let current_view = self
                    .pinned_folder(id)
                    .map_or(FolderView::Grid, |folder| folder.view);
                items.push(MenuItem::Header(t.folder_sort_by.into()));
                for (cmd, label, sort) in [
                    (CMD_FOLDER_SORT_NAME, t.folder_sort_name, FolderSort::Name),
                    (
                        CMD_FOLDER_SORT_ADDED,
                        t.folder_sort_date_added,
                        FolderSort::DateAdded,
                    ),
                    (
                        CMD_FOLDER_SORT_MODIFIED,
                        t.folder_sort_date_modified,
                        FolderSort::DateModified,
                    ),
                    (CMD_FOLDER_SORT_KIND, t.folder_sort_kind, FolderSort::Kind),
                ] {
                    items.push(MenuItem::Action {
                        command: cmd,
                        label: label.into(),
                        checked: current_sort == sort,
                        enabled: true,
                        icon: None,
                    });
                }
                items.push(MenuItem::Separator);
                items.push(MenuItem::Header(t.folder_view_as.into()));
                for (cmd, label, view) in [
                    (CMD_FOLDER_VIEW_GRID, t.folder_view_grid, FolderView::Grid),
                    (CMD_FOLDER_VIEW_FAN, t.folder_view_fan, FolderView::Fan),
                    (CMD_FOLDER_VIEW_LIST, t.folder_view_list, FolderView::List),
                ] {
                    items.push(MenuItem::Action {
                        command: cmd,
                        label: label.into(),
                        checked: current_view == view,
                        enabled: true,
                        icon: None,
                    });
                }
                items.push(MenuItem::Separator);
                items.push(MenuItem::action(CMD_OPEN, t.open_in_explorer));
                items.push(MenuItem::action(
                    CMD_PINNED_FOLDER_REMOVE,
                    t.remove_from_dock,
                ));
            }
            // The folder is chosen in Settings, so changing it opens them.
            Role::Shortcuts => {
                items.push(MenuItem::action(CMD_OPEN, t.open));
                items.push(MenuItem::action(CMD_SETTINGS, t.change_folder));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action(CMD_REMOVE_FOLDER, t.remove_from_dock));
            }
            Role::Trash => {
                items.push(MenuItem::action(CMD_OPEN, t.open));
                items.push(MenuItem::Separator);
                items.push(MenuItem::Action {
                    command: CMD_EMPTY_BIN,
                    label: t.empty_bin.into(),
                    checked: false,
                    enabled: self.bin_full,
                    icon: None,
                });
            }
        }
        if fixed_item_preference(role).is_some() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::action(CMD_HIDE_FIXED, t.remove_from_dock));
        }
        (items, end_task, jump)
    }

    pub(super) fn on_command(
        &mut self,
        target: MenuTarget,
        command: u32,
        point: POINT,
    ) -> Result<Option<Outside>> {
        if matches!(&target, MenuTarget::Weather) {
            return self.weather_command(command, point);
        }
        if matches!(&target, MenuTarget::Clock) {
            return self.clock_command(command);
        }
        if let MenuTarget::IconColor { id } = target {
            return self.icon_color_command(id, command);
        }
        let MenuTarget::Entry {
            id,
            role,
            windows,
            end_task,
            jump,
        } = target
        else {
            return match command {
                CMD_QUIT_DOCK => Ok(Some(Outside::QuitDock)),
                CMD_TOGGLE_HIDING => self.toggle_hiding().map(|()| None),
                CMD_TASK_MANAGER => Ok(Some(Outside::Open("taskmgr.exe".into()))),
                CMD_WINDOWS_SETTINGS => Ok(Some(Outside::Open("ms-settings:".into()))),
                CMD_ADD_FOLDER => Ok(Some(Outside::PickPinnedFolder)),
                CMD_SETTINGS => Ok(Some(Outside::OpenSettings {
                    page: SettingsPage::Any,
                    point,
                })),
                _ => Ok(None),
            };
        };
        Ok(match command {
            // The colors open where this menu was.
            CMD_ICON_COLOR => self.icon_color_menu(id, point),
            CMD_OPEN if role == Role::Group => {
                self.open_group_view(&id)?;
                None
            }
            // The group's apps go back to the dock, in its place.
            CMD_UNGROUP => {
                self.close_group_view();
                self.roster.dissolve(&id);
                save_settings(&self.roster, &self.config);
                self.refresh()?;
                None
            }
            CMD_OPEN if role == Role::Start => Some(self.open_start(self.start_anchor())),
            CMD_OPEN if role == Role::Window => {
                window_of(&id).and_then(|hwnd| self.activating(vec![hwnd]))
            }
            CMD_CLOSE_WINDOW => {
                launcher::close(&window_of(&id).into_iter().collect::<Vec<_>>());
                None
            }
            CMD_SETTINGS => Some(Outside::OpenSettings {
                page: SettingsPage::Any,
                point,
            }),
            CMD_HIDE_FIXED => {
                let saved = hide_fixed_item(&muelle_config::default_path(), role)?;
                self.config.show_start = saved.show_start;
                self.config.show_downloads = saved.show_downloads;
                self.config.show_trash = saved.show_trash;
                self.refresh()?;
                None
            }
            CMD_ADD_SEPARATOR => {
                if self.roster.add_separator_after(&id).is_some() {
                    save_settings(&self.roster, &self.config);
                    self.refresh()?;
                }
                None
            }
            CMD_REMOVE_SEPARATOR => {
                self.roster.unpin(&id);
                save_settings(&self.roster, &self.config);
                self.refresh()?;
                None
            }
            CMD_FORGET_RECENT => {
                if self.roster.forget_recent(&id) {
                    save_settings(&self.roster, &self.config);
                    self.refresh()?;
                }
                None
            }
            CMD_REMOVE_FOLDER => {
                if let Err(error) = forget_shortcuts_folder(&self.config) {
                    eprintln!("muelle: {error}");
                }
                self.config.shortcuts_folder = None;
                self.refresh()?;
                None
            }
            CMD_PINNED_FOLDER_REMOVE => {
                self.unpin_folder(&id)?;
                None
            }
            CMD_FOLDER_SORT_NAME => {
                self.set_folder_sort(&id, FolderSort::Name)?;
                None
            }
            CMD_FOLDER_SORT_ADDED => {
                self.set_folder_sort(&id, FolderSort::DateAdded)?;
                None
            }
            CMD_FOLDER_SORT_MODIFIED => {
                self.set_folder_sort(&id, FolderSort::DateModified)?;
                None
            }
            CMD_FOLDER_SORT_KIND => {
                self.set_folder_sort(&id, FolderSort::Kind)?;
                None
            }
            CMD_FOLDER_VIEW_GRID => {
                self.set_folder_view(&id, FolderView::Grid)?;
                None
            }
            CMD_FOLDER_VIEW_FAN => {
                self.set_folder_view(&id, FolderView::Fan)?;
                None
            }
            CMD_FOLDER_VIEW_LIST => {
                self.set_folder_view(&id, FolderView::List)?;
                None
            }
            CMD_OPEN => {
                if role == Role::App {
                    self.start_bounce(id.clone(), None);
                }
                Some(Outside::Open(id))
            }
            CMD_TOGGLE_PIN => {
                // Unpinning here also unpins on the Windows taskbar, as there is
                // only one taskbar for the user. Pinning cannot go the other way.
                let on_taskbar = self
                    .config
                    .taskbar_pins
                    .as_ref()
                    .is_some_and(|pins| pins.contains(&id));
                let unpinning = self.roster.is_pinned(&id);
                if unpinning {
                    self.roster.unpin(&id);
                    pins::forget_shortcut(&id);
                } else {
                    self.roster.pin(&id);
                }
                save_settings(&self.roster, &self.config);
                self.refresh()?;
                (unpinning && on_taskbar).then_some(Outside::UnpinFromTaskbar(id))
            }
            CMD_RUN_AS_ADMIN => Some(Outside::OpenAsAdmin(id)),
            CMD_REVEAL => Some(Outside::Reveal(id)),
            CMD_QUIT_APP => {
                launcher::close(&windows);
                None
            }
            CMD_END_TASK => end_task.map(Outside::EndTask),
            CMD_EMPTY_BIN => Some(Outside::EmptyBin),
            command if command >= CMD_JUMP => {
                let target = jump.into_iter().nth((command - CMD_JUMP) as usize);
                target.map(|target| {
                    self.start_bounce(id.clone(), None);
                    Outside::OpenJump {
                        target,
                        program: id,
                    }
                })
            }
            window => {
                let index = window.checked_sub(CMD_WINDOW).map(|index| index as usize);
                index
                    .and_then(|index| windows.get(index))
                    .and_then(|&hwnd| self.activating(vec![hwnd]))
            }
        })
    }
}

/// Where Start opens for `stage`'s Start icon at rest, if it has one.
fn rest_start_anchor(stage: &Stage) -> Option<launcher::StartAnchor> {
    let index = stage
        .key
        .entries
        .iter()
        .position(|e| e.role == Role::Start)?;
    let rest = magnify(&stage.layout, 0.0, 0.0, &stage.magnifier);
    Some(stage.start_anchor(*rest.rects.get(index)?))
}
