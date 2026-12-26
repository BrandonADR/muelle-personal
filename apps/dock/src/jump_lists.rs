//! Apps' jump lists, read away from the UI thread.
//!
//! Reading one asks the shell about every recent file and its icon: up to half
//! a second the first time, and as long as a cloud or network folder takes to
//! answer. The dock never waits longer than [`WAIT_FIRST`] for it: the menu
//! then opens with the last list read, or without one.

use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use muelle_shell::jumplist::{self, Group};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

/// The pointer rests this long on an icon before its list is read ahead, so
/// that crossing the dock reads none.
const REST: Duration = Duration::from_millis(120);
/// A list this recent is shown without reading it again.
const FRESH: Duration = Duration::from_secs(5);
/// How long the menu waits for a list never read, and for a newer one.
const WAIT_FIRST: Duration = Duration::from_millis(350);
const WAIT_NEWER: Duration = Duration::from_millis(100);
/// A read this long is left behind, and the other apps get a new thread.
const STUCK: Duration = Duration::from_secs(3);

type Read = dyn Fn(&str, &[isize]) -> Vec<Group> + Send + Sync;

struct Request {
    id: String,
    windows: Vec<isize>,
    /// When to read it, unless another app is wanted before.
    due: Instant,
}

#[derive(Default)]
struct State {
    /// Only the last app wanted matters: there is one pointer.
    wanted: Option<Request>,
    /// What each thread is reading, by app. An app whose read is stuck stays
    /// here, so it is not asked for again.
    reading: HashMap<String, Instant>,
    lists: HashMap<String, (Instant, Vec<Group>)>,
    /// The thread that takes requests; an older one ends after its read.
    worker: u64,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    read: Box<Read>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct JumpLists(Arc<Shared>);

impl Default for JumpLists {
    fn default() -> Self {
        Self::new(jumplist::for_dock_item)
    }
}

impl Drop for JumpLists {
    fn drop(&mut self) {
        self.0.state().closed = true;
        self.0.changed.notify_all();
    }
}

impl JumpLists {
    fn new(read: impl Fn(&str, &[isize]) -> Vec<Group> + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            read: Box::new(read),
        }))
    }

    /// The pointer moved on `id`: its list is read if it stays there.
    pub fn prepare(&self, id: &str, windows: impl FnOnce() -> Vec<isize>) {
        let mut state = self.0.state();
        let waiting = state.wanted.as_ref().is_some_and(|wanted| wanted.id == id);
        if !waiting {
            self.request(&mut state, id, windows, REST);
        }
    }

    /// The pointer left the icons before resting on one.
    pub fn forget_wanted(&self) {
        self.0.state().wanted = None;
    }

    /// The list of dock item `id` for its menu, waiting only briefly.
    pub fn get(&self, id: &str, windows: &[isize]) -> Vec<Group> {
        let mut state = self.0.state();
        self.request(&mut state, id, || windows.to_vec(), Duration::ZERO);
        let asked = Instant::now();
        let wait = if state.lists.contains_key(id) {
            WAIT_NEWER
        } else {
            WAIT_FIRST
        };
        loop {
            let left = wait.saturating_sub(asked.elapsed());
            let fresh = is_fresh(&state, id);
            if fresh || left.is_zero() {
                if !fresh {
                    muelle_shell::log::line(&format!(
                        "lista de accesos de `{id}`: no llegó en {} ms; el menú se abre sin esperarla",
                        wait.as_millis()
                    ));
                }
                return state
                    .lists
                    .get(id)
                    .map(|(_, groups)| groups.clone())
                    .unwrap_or_default();
            }
            state = self
                .0
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn request(
        &self,
        state: &mut State,
        id: &str,
        windows: impl FnOnce() -> Vec<isize>,
        delay: Duration,
    ) {
        if is_fresh(state, id) || state.reading.contains_key(id) {
            state.wanted = None;
            return;
        }
        state.wanted = Some(Request {
            id: id.to_owned(),
            windows: windows(),
            due: Instant::now() + delay,
        });
        let stuck = state
            .reading
            .values()
            .all(|started| started.elapsed() > STUCK);
        // The first request, or every thread is held by a read that hangs.
        if state.worker == 0 || (stuck && !state.reading.is_empty()) {
            for app in state.reading.keys() {
                muelle_shell::log::line(&format!(
                    "lista de accesos de `{app}`: Windows no responde; se sigue sin ella"
                ));
            }
            state.worker += 1;
            let (shared, worker) = (Arc::clone(&self.0), state.worker);
            if let Err(error) = thread::Builder::new()
                .name("muelle-jump-lists".into())
                .spawn(move || work(&shared, worker))
            {
                state.worker = 0;
                muelle_shell::log::line(&format!("listas de accesos: {error}"));
            }
        }
        self.0.changed.notify_all();
    }
}

fn is_fresh(state: &State, id: &str) -> bool {
    state
        .lists
        .get(id)
        .is_some_and(|(read, _)| read.elapsed() < FRESH)
}

fn work(shared: &Shared, worker: u64) {
    // SAFETY: The thread owns its COM apartment and balances initialization
    // after every shell interface is released.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let mut state = shared.state();
    while !state.closed && state.worker == worker {
        let left = state
            .wanted
            .as_ref()
            .map(|request| request.due.saturating_duration_since(Instant::now()));
        state = match left {
            None => shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner),
            Some(left) if !left.is_zero() => {
                shared
                    .changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            Some(_) => {
                let Some(Request { id, windows, .. }) = state.wanted.take() else {
                    continue;
                };
                state.reading.insert(id.clone(), Instant::now());
                // Never hold the state while calling shell extensions.
                drop(state);
                let groups = (shared.read)(&id, &windows);
                let mut state = shared.state();
                state.reading.remove(&id);
                state.lists.insert(id, (Instant::now(), groups));
                shared.changed.notify_all();
                state
            }
        };
    }
    drop(state);
    if com.is_ok() {
        // SAFETY: Balances successful initialization on this thread.
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::channel,
    };

    use muelle_shell::jumplist::Section;

    use super::*;

    fn list(name: &str) -> Vec<Group> {
        vec![Group {
            section: Section::Custom(name.to_owned()),
            entries: Vec::new(),
        }]
    }

    #[test]
    fn a_list_that_never_arrives_neither_holds_the_menu_nor_the_other_apps() {
        let (release, held) = channel::<()>();
        let held = Mutex::new(held);
        let lists = JumpLists::new(move |id, _| {
            if id == "stuck"
                && let Ok(held) = held.lock()
            {
                let _ = held.recv();
            }
            list(id)
        });
        let asked = Instant::now();
        assert!(lists.get("stuck", &[]).is_empty());
        assert!(asked.elapsed() < WAIT_FIRST * 3);
        thread::sleep(STUCK);
        assert_eq!(lists.get("other", &[]).len(), 1);
        // Asked again, it does not hold another thread.
        assert!(lists.get("stuck", &[]).is_empty());
        assert_eq!(lists.0.state().worker, 2);
        // Late, it is still kept for the next menu.
        assert!(release.send(()).is_ok());
        assert_eq!(lists.get("stuck", &[]).len(), 1);
    }

    #[test]
    fn only_an_icon_the_pointer_rests_on_is_read_ahead_and_once() {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let lists = JumpLists::new(move |id, _| {
            count.fetch_add(1, Ordering::Relaxed);
            list(id)
        });
        for id in ["a", "b", "c"] {
            lists.prepare(id, Vec::new);
        }
        thread::sleep(REST * 4);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(lists.get("c", &[]).len(), 1);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        lists.prepare("a", Vec::new);
        lists.forget_wanted();
        thread::sleep(REST * 3);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[ignore = "reads this PC's jump lists"]
    fn native_jump_lists_are_ready_when_the_menu_opens() {
        let explorer = format!(
            "{}\\explorer.exe",
            std::env::var("WINDIR").unwrap_or_default().to_lowercase()
        );
        let lists = JumpLists::default();
        let asked = Instant::now();
        let first = lists.get(&explorer, &[]).len();
        println!("sin preparar: {first} grupos en {:?}", asked.elapsed());
        thread::sleep(FRESH + Duration::from_millis(100));
        lists.prepare(&explorer, Vec::new);
        thread::sleep(Duration::from_millis(600));
        let asked = Instant::now();
        let ready = lists.get(&explorer, &[]).len();
        println!("preparada: {ready} grupos en {:?}", asked.elapsed());
        assert!(asked.elapsed() < Duration::from_millis(20));
    }
}
