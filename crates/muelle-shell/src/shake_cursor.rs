//! Low-level mouse shake detector for macOS-style "Shake mouse pointer to
//! locate" on Windows 10 and Windows 11.
//!
//! Runs a lightweight `WH_MOUSE_LL` hook on a dedicated thread only while the
//! feature is enabled in Settings. The callback performs zero allocations and
//! only posts `message` to the dock window when rapid horizontal reversals are
//! detected.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, AtomicU8, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HHOOK, MSG, MSLLHOOKSTRUCT, PostMessageW,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_MOUSE_LL,
    WM_MOUSEMOVE, WM_QUIT,
};

/// Default shake sensitivity level (1 = least sensitive, 10 = most sensitive).
pub const DEFAULT_SENSITIVITY: u8 = 5;
/// Minimum spacing between posted notifications (ms) while shaking continues.
const NOTIFY_THROTTLE_MS: u64 = 80;

#[derive(Clone, Copy, Debug)]
struct ShakeThresholds {
    window_ms: u64,
    min_segment_px: i32,
    min_reversals: usize,
    min_travel_px: i32,
}

impl ShakeThresholds {
    /// Maps user sensitivity `1..=10` (1 = requires vigorous shaking, 5 = balanced,
    /// 10 = very easy to trigger) to concrete gesture thresholds.
    fn for_sensitivity(level: u8) -> Self {
        let clamped = level.clamp(1, 10);
        // `t` runs 0.0 (level 1, least sensitive) -> 1.0 (level 10, most sensitive).
        let t = f32::from(clamped - 1) / 9.0;
        let lerp_i32 = |lo: i32, hi: i32| (lo as f32 + (hi - lo) as f32 * t).round() as i32;
        Self {
            window_ms: lerp_i32(420, 560) as u64,
            min_segment_px: lerp_i32(45, 12),
            min_reversals: lerp_i32(7, 4) as usize,
            min_travel_px: lerp_i32(760, 240),
        }
    }
}

/// Pure state machine that detects rapid side-to-side mouse shaking.
#[derive(Debug, Default)]
pub struct ShakeDetector {
    last_x: Option<i32>,
    last_dir: i8,
    accum_dx: i32,
    reversals: VecDeque<(u64, i32)>,
    last_notified_ms: Option<u64>,
}

impl ShakeDetector {
    /// Feeds a mouse X coordinate and monotonic timestamp (ms) using the default
    /// sensitivity. Returns `true` when a shake gesture is detected (or sustained).
    pub fn on_move(&mut self, x: i32, now_ms: u64) -> bool {
        self.on_move_with_sensitivity(x, now_ms, DEFAULT_SENSITIVITY)
    }

    /// Feeds a mouse X coordinate and monotonic timestamp (ms) using a custom
    /// sensitivity level (`1..=10`).
    pub fn on_move_with_sensitivity(&mut self, x: i32, now_ms: u64, sensitivity: u8) -> bool {
        let cfg = ShakeThresholds::for_sensitivity(sensitivity);
        let Some(prev_x) = self.last_x.replace(x) else {
            return false;
        };
        let dx = x - prev_x;
        if dx == 0 {
            return false;
        }
        let dir: i8 = if dx > 0 { 1 } else { -1 };

        // Evict stale reversals outside the sliding window.
        while let Some(&(t, _)) = self.reversals.front() {
            if now_ms.saturating_sub(t) > cfg.window_ms {
                self.reversals.pop_front();
            } else {
                break;
            }
        }

        if self.last_dir == 0 {
            self.last_dir = dir;
            self.accum_dx = dx.abs();
            return false;
        }

        if dir == self.last_dir {
            self.accum_dx = self.accum_dx.saturating_add(dx.abs());
            return false;
        }

        // Direction reversed: record the completed segment if it wasn't tiny jitter.
        if self.accum_dx >= cfg.min_segment_px {
            self.reversals.push_back((now_ms, self.accum_dx));
            self.last_dir = dir;
            self.accum_dx = dx.abs();
        } else {
            // Tiny noise wobble; flip direction without counting as a full reversal.
            self.last_dir = dir;
            self.accum_dx = dx.abs();
            return false;
        }

        let total_travel: i32 = self
            .reversals
            .iter()
            .map(|&(_, d)| d)
            .fold(0i32, i32::saturating_add);
        if self.reversals.len() >= cfg.min_reversals && total_travel >= cfg.min_travel_px {
            let throttled = self
                .last_notified_ms
                .is_some_and(|t| now_ms.saturating_sub(t) < NOTIFY_THROTTLE_MS);
            if !throttled {
                self.last_notified_ms = Some(now_ms);
                return true;
            }
        }
        false
    }
}

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static TARGET_MSG: AtomicU32 = AtomicU32::new(0);
static SENSITIVITY: AtomicU8 = AtomicU8::new(DEFAULT_SENSITIVITY);

/// Updates the active shake sensitivity (`1..=10`) immediately without restarting the hook.
pub fn set_sensitivity(level: u8) {
    SENSITIVITY.store(level.clamp(1, 10), Ordering::Relaxed);
}

thread_local! {
    static DETECTOR: RefCell<ShakeDetector> = RefCell::new(ShakeDetector::default());
}

unsafe extern "system" fn mouse_hook_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 && w.0 as u32 == WM_MOUSEMOVE {
        // SAFETY: For HC_ACTION on WH_MOUSE_LL, `l` points to a valid `MSLLHOOKSTRUCT`.
        let info = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        let sensitivity = SENSITIVITY.load(Ordering::Relaxed);
        let triggered = DETECTOR.with(|d| {
            d.borrow_mut()
                .on_move_with_sensitivity(info.pt.x, u64::from(info.time), sensitivity)
        });
        if triggered {
            let raw_hwnd = TARGET_HWND.load(Ordering::Relaxed);
            let msg = TARGET_MSG.load(Ordering::Relaxed);
            if raw_hwnd != 0 && msg != 0 {
                // SAFETY: Posts a lightweight notification to our own dock window.
                unsafe {
                    let _ = PostMessageW(Some(HWND(raw_hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    // SAFETY: Always forwards the event to the next hook in the chain.
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Active low-level mouse shake watcher. Stops and unhooks cleanly on `Drop`.
pub struct ShakeWatch {
    thread_id: u32,
    join: Option<JoinHandle<()>>,
}

impl ShakeWatch {
    /// Starts watching mouse motion and posts `message` to `hwnd` on shake.
    #[must_use]
    pub fn start(hwnd: isize, message: u32, sensitivity: u8) -> Option<Self> {
        TARGET_HWND.store(hwnd, Ordering::Relaxed);
        TARGET_MSG.store(message, Ordering::Relaxed);
        set_sensitivity(sensitivity);

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::Builder::new()
            .name("muelle-shake-cursor".into())
            .spawn(move || {
                // SAFETY: Installs a WH_MOUSE_LL hook owned by this dedicated message loop thread.
                unsafe {
                    let tid = GetCurrentThreadId();
                    let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0);
                    let Ok(hook) = hook else {
                        let _ = tx.send(None);
                        return;
                    };
                    let _ = tx.send(Some(tid));
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(HHOOK(hook.0));
                }
            })
            .ok()?;

        match rx.recv().ok().flatten() {
            Some(thread_id) => Some(Self {
                thread_id,
                join: Some(handle),
            }),
            None => {
                let _ = handle.join();
                None
            }
        }
    }
}

impl Drop for ShakeWatch {
    fn drop(&mut self) {
        TARGET_HWND.store(0, Ordering::Relaxed);
        TARGET_MSG.store(0, Ordering::Relaxed);
        if self.thread_id != 0 {
            // SAFETY: Signals the hook thread's message loop to exit cleanly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_rapid_horizontal_shake_and_ignores_normal_motion() {
        let mut det = ShakeDetector::default();
        // Smooth straight motion across the screen should never trigger.
        for i in 0..20 {
            assert!(!det.on_move(i * 40, i as u64 * 16));
        }

        // Slow back-and-forth outside the time window should not trigger.
        let mut slow = ShakeDetector::default();
        assert!(!slow.on_move(500, 1000));
        assert!(!slow.on_move(600, 1300));
        assert!(!slow.on_move(500, 1900));
        assert!(!slow.on_move(600, 2600));
        assert!(!slow.on_move(500, 3300));

        // Rapid side-to-side shake triggers reliably at default sensitivity.
        let mut fast = ShakeDetector::default();
        let samples = [
            (500, 100),
            (620, 130),
            (480, 170),
            (630, 210),
            (470, 250),
            (640, 290),
            (460, 330),
            (630, 370),
        ];
        let mut fired = false;
        for (x, t) in samples {
            if fast.on_move(x, t) {
                fired = true;
            }
        }
        assert!(fired);
    }

    #[test]
    fn sensitivity_scales_trigger_difficulty() {
        // A mild shake that triggers at high sensitivity (10) should NOT trigger at low sensitivity (1).
        let mild = [
            (500, 100),
            (570, 140),
            (500, 180),
            (570, 220),
            (500, 260),
            (570, 300),
        ];
        let mut low = ShakeDetector::default();
        let mut high = ShakeDetector::default();
        let low_fired = mild
            .iter()
            .any(|&(x, t)| low.on_move_with_sensitivity(x, t, 1));
        let high_fired = mild
            .iter()
            .any(|&(x, t)| high.on_move_with_sensitivity(x, t, 10));
        assert!(!low_fired);
        assert!(high_fired);
    }
}
