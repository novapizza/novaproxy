//! Efficiency mode: the green leaf in Windows Task Manager.
//!
//! Only when **nobody is looking and nothing is going through the proxy**: the
//! window is minimized or hidden, and no flow has been seen for [`IDLE`].
//! Never on loss of focus alone. A debugging proxy does its work while the user
//! is in another window, and throttling it then would slow the very traffic
//! being debugged, skew its timings, and, with the system proxy on, slow every
//! request on the machine. (Agreed in `notes/2026-11-07-efficiency-mode.md`.)
//!
//! Entering sets EcoQoS (`PROCESS_POWER_THROTTLING_EXECUTION_SPEED`) and idle
//! priority; the first new flow, or the window coming back, undoes both at
//! once. That first request is served before the switch back: one system
//! call, which is acceptable.
//!
//! macOS has no switch to flip: App Nap applies by itself once the app stops
//! waking up, which is what the visibility-aware timers in the UI and the
//! sleeping stream thread (`state::UiStream`) are for. Elsewhere this module
//! only tracks state.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Quiet time, window hidden, before efficiency mode starts. Long enough that
/// sparse background traffic (a poll a minute) mostly keeps it off.
pub const IDLE: Duration = Duration::from_secs(60);

pub struct Efficiency {
    /// Monotonic origin for `last_traffic_ms`.
    origin: Instant,
    last_traffic_ms: AtomicU64,
    hidden: Mutex<bool>,
    wake: Condvar,
    active: AtomicBool,
    /// The OS switch; replaced in tests, which must not throttle themselves.
    apply: fn(bool) -> std::io::Result<()>,
}

impl Default for Efficiency {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
            last_traffic_ms: AtomicU64::new(0),
            hidden: Mutex::new(false),
            wake: Condvar::new(),
            active: AtomicBool::new(false),
            apply: platform::set_efficient,
        }
    }
}

/// Whether to be in efficiency mode, given the window and how long the proxy
/// has been quiet.
pub fn should_throttle(hidden: bool, quiet_for: Duration) -> bool {
    hidden && quiet_for >= IDLE
}

impl Efficiency {
    pub fn new() -> Self {
        Self::default()
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn quiet_for(&self) -> Duration {
        Duration::from_millis(self.now_ms().saturating_sub(self.last_traffic_ms.load(Ordering::Relaxed)))
    }

    /// A flow was seen. Leaves efficiency mode at once if it was on. Called for
    /// every flow snapshot, so the common path is one atomic store and one load.
    pub fn note_traffic(&self) {
        self.last_traffic_ms.store(self.now_ms(), Ordering::Relaxed);
        if self.active.load(Ordering::Relaxed) {
            self.leave();
            // Let the watcher start counting the quiet period again.
            self.wake.notify_one();
        }
    }

    /// The window was minimized or hidden (`true`), or shown again.
    pub fn set_hidden(&self, hidden: bool) {
        let mut h = self.hidden.lock().unwrap();
        if *h == hidden {
            return;
        }
        *h = hidden;
        drop(h);
        if !hidden {
            self.leave();
        }
        self.wake.notify_one();
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Start the watcher thread. It sleeps until the window is hidden, then
    /// until the quiet period is over.
    pub fn spawn_watcher(self: &std::sync::Arc<Self>) {
        let me = std::sync::Arc::clone(self);
        std::thread::Builder::new()
            .name("efficiency".into())
            .spawn(move || me.watch())
            .expect("spawn efficiency thread");
    }

    fn watch(&self) {
        let mut hidden = self.hidden.lock().unwrap();
        loop {
            if !*hidden || self.is_active() {
                // Shown, or already throttled: nothing to do until that changes.
                hidden = self.wake.wait(hidden).unwrap();
                continue;
            }
            let quiet = self.quiet_for();
            if should_throttle(*hidden, quiet) {
                self.enter();
                continue;
            }
            let (h, _) = self.wake.wait_timeout(hidden, IDLE - quiet).unwrap();
            hidden = h;
        }
    }

    fn enter(&self) {
        if self.active.swap(true, Ordering::Relaxed) {
            return;
        }
        match (self.apply)(true) {
            Ok(()) => tracing::info!("efficiency mode on: window hidden, no traffic for {}s", IDLE.as_secs()),
            Err(e) => tracing::debug!("efficiency mode unavailable: {e}"),
        }
    }

    fn leave(&self) {
        if !self.active.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Err(e) = (self.apply)(false) {
            tracing::warn!("could not leave efficiency mode: {e}");
        } else {
            tracing::info!("efficiency mode off");
        }
    }
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, ProcessPowerThrottling, SetPriorityClass, SetProcessInformation, IDLE_PRIORITY_CLASS,
        NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_STATE,
    };

    /// EcoQoS plus idle priority on, or both back to normal. Together they are
    /// what Task Manager shows as the leaf.
    pub fn set_efficient(on: bool) -> std::io::Result<()> {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            // Leaving: the mask stays under our control, the bit cleared, so
            // Windows does not fall back to its own heuristics for us.
            StateMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
        };
        // SAFETY: the pseudo-handle from GetCurrentProcess needs no closing,
        // and `state` outlives the call with the size we pass.
        unsafe {
            let process = GetCurrentProcess();
            if SetProcessInformation(
                process,
                ProcessPowerThrottling,
                &state as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let class = if on { IDLE_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
            if SetPriorityClass(process, class) == 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    /// Nothing to switch: see the module note.
    pub fn set_efficient(_on: bool) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "only Windows has an efficiency mode switch"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_hidden_and_quiet_together() {
        assert!(should_throttle(true, IDLE));
        assert!(should_throttle(true, IDLE * 3));
        assert!(!should_throttle(true, IDLE - Duration::from_secs(1)), "traffic too recent");
        assert!(!should_throttle(false, IDLE * 10), "visible, even if unfocused and quiet");
    }

    fn inert() -> Efficiency {
        Efficiency { apply: |_| Ok(()), ..Efficiency::default() }
    }

    #[test]
    fn traffic_and_showing_the_window_both_leave_at_once() {
        let e = inert();
        e.set_hidden(true);
        e.enter();
        assert!(e.is_active());
        e.note_traffic();
        assert!(!e.is_active(), "the first flow leaves efficiency mode");

        e.enter();
        e.set_hidden(false);
        assert!(!e.is_active(), "showing the window leaves it");
    }

    #[test]
    fn noting_traffic_resets_the_quiet_period() {
        let e = inert();
        std::thread::sleep(Duration::from_millis(20));
        assert!(e.quiet_for() >= Duration::from_millis(20));
        e.note_traffic();
        assert!(e.quiet_for() < Duration::from_millis(20));
    }
}
