//! The search window runs in a process of its own (`muelle.exe
//! --search-worker`), which the dock starts while search is on. It exits by
//! itself when the dock does.

use std::{
    env, process,
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use muelle_shell::{launcher, search_link};

/// The setting in effect, for the menu bar's button.
static ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_REVIVE: Mutex<Option<Instant>> = Mutex::new(None);
const REVIVE_COOLDOWN: Duration = Duration::from_secs(15);

/// Starts the search process as the dock starts, if search is on. A previous
/// dock's process may still be closing; the new one waits for it.
pub fn launch(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if enabled {
        start();
    }
}

/// Starts, updates or closes the search process after the settings change.
/// Never waits for it.
pub fn sync(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
    if !enabled {
        search_link::quit();
    } else if search_link::is_running() {
        search_link::reload();
    } else {
        start();
    }
}

/// The dock's Start button while Launchpad takes Start's place.
pub fn open_launchpad() {
    if !search_link::show_launchpad() {
        start_and_deliver(search_link::open_launchpad_from_start);
    }
}

/// Ensures Muelle's Start Menu / Launchpad opens and refreshes its `WinKey`
/// hook after intercepting an unexpected native Windows Start Menu uncloak.
pub fn open_launchpad_from_start() {
    if !search_link::open_launchpad_from_start() {
        start_and_deliver(search_link::open_launchpad_from_start);
    }
}

/// Revives `--search-worker` in the background if it exited unexpectedly while
/// search / Start replacement is enabled, rate-limited so it can never loop.
pub fn ensure_running() {
    if !ENABLED.load(Ordering::Relaxed) || search_link::is_running() {
        return;
    }
    let allowed = {
        let mut guard = LAST_REVIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if guard.is_some_and(|at| now.saturating_duration_since(at) < REVIVE_COOLDOWN) {
            false
        } else {
            *guard = Some(now);
            true
        }
    };
    if allowed {
        start();
    }
}

fn start_and_deliver(deliver: fn() -> bool) {
    start();
    let _ = thread::Builder::new()
        .name("muelle-search-open".into())
        .spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(1_500);
            while Instant::now() < deadline {
                if deliver() {
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
}

/// The menu bar's search button: the search window, or Windows Search while
/// ours is off or not running.
pub fn open() {
    let enabled = ENABLED.load(Ordering::Relaxed);
    if enabled && search_link::show() {
        return;
    }
    launcher::open_search();
    // If it stopped by itself, have it ready for next time.
    if enabled {
        start();
    }
}

fn start() {
    // A second copy started meanwhile leaves the first in charge.
    let started = env::current_exe().and_then(|exe| {
        Command::new(exe)
            .args([muelle_search::FLAG, &process::id().to_string()])
            .spawn()
    });
    if let Err(error) = started {
        muelle_shell::log::line(&format!("no se pudo iniciar la búsqueda: {error}"));
    }
}
