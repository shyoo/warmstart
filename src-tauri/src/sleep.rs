//! Trait-abstracted OS sleep inhibition matching `applyPreventSleep` in `src/main/index.ts`.
//!
//! Uses `ES_CONTINUOUS | ES_SYSTEM_REQUIRED` on Windows so the machine stays awake for running
//! agents without forcing the display on. Pauses automatically around Sleep/Hibernate transitions.

use std::fmt;
use std::sync::{Arc, Mutex};

pub trait SleepBlockerBackend: Send + Sync + fmt::Debug {
    fn acquire(&self) -> Result<(), String>;
    fn release(&self) -> Result<(), String>;
}

/// Platform sleep blocker implementation.
#[derive(Debug, Default)]
pub struct OsSleepBlocker;

impl OsSleepBlocker {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "windows")]
mod win_sleep {
    pub const ES_CONTINUOUS: u32 = 0x8000_0000;
    pub const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn SetThreadExecutionState(es_flags: u32) -> u32;
    }
}

#[cfg(target_os = "windows")]
impl SleepBlockerBackend for OsSleepBlocker {
    fn acquire(&self) -> Result<(), String> {
        // SAFETY: `SetThreadExecutionState` has no pointer arguments or aliasing requirements.
        let prev = unsafe {
            win_sleep::SetThreadExecutionState(
                win_sleep::ES_CONTINUOUS | win_sleep::ES_SYSTEM_REQUIRED,
            )
        };
        if prev == 0 {
            Err("SetThreadExecutionState(ES_SYSTEM_REQUIRED) failed".to_string())
        } else {
            Ok(())
        }
    }

    fn release(&self) -> Result<(), String> {
        let prev = unsafe { win_sleep::SetThreadExecutionState(win_sleep::ES_CONTINUOUS) };
        if prev == 0 {
            Err("SetThreadExecutionState(ES_CONTINUOUS) failed".to_string())
        } else {
            Ok(())
        }
    }
}

#[cfg(not(target_os = "windows"))]
impl SleepBlockerBackend for OsSleepBlocker {
    fn acquire(&self) -> Result<(), String> {
        // macOS (`IOPMAssertionCreateWithName`) and Linux (`systemd-inhibit`) keep safe no-op
        // defaults in headless/unprivileged builds so toggling `preventSleep` never crashes.
        Ok(())
    }

    fn release(&self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug, Default)]
struct InhibitorState {
    desired: bool,
    power_transition: bool,
    active: bool,
}

/// Idempotent controller ensuring `acquire()` and `release()` fire only on actual transitions
/// of `desired && !power_transition`.
#[derive(Debug)]
pub struct SleepInhibitor {
    backend: Arc<dyn SleepBlockerBackend>,
    state: Mutex<InhibitorState>,
}

impl SleepInhibitor {
    pub fn new(backend: Arc<dyn SleepBlockerBackend>) -> Self {
        Self {
            backend,
            state: Mutex::new(InhibitorState::default()),
        }
    }

    pub fn set_desired(&self, desired: bool) -> bool {
        self.apply(|s| s.desired = desired)
    }

    pub fn set_power_transition(&self, in_transition: bool) -> bool {
        self.apply(|s| s.power_transition = in_transition)
    }

    pub fn is_active(&self) -> bool {
        self.state
            .lock()
            .expect("sleep inhibitor mutex poisoned")
            .active
    }

    pub fn dispose(&self) {
        let should_release = {
            let mut s = self.state.lock().expect("sleep inhibitor mutex poisoned");
            s.desired = false;
            if s.active {
                s.active = false;
                true
            } else {
                false
            }
        };
        if should_release {
            let _ = self.backend.release();
        }
    }

    fn apply(&self, mutate: impl FnOnce(&mut InhibitorState)) -> bool {
        let action = {
            let mut s = self.state.lock().expect("sleep inhibitor mutex poisoned");
            mutate(&mut s);
            let want = s.desired && !s.power_transition;
            if want && !s.active {
                Some(true)
            } else if !want && s.active {
                Some(false)
            } else {
                None
            }
        };

        if let Some(acquire) = action {
            let res = if acquire {
                self.backend.acquire()
            } else {
                self.backend.release()
            };
            if res.is_ok() {
                let mut s = self.state.lock().expect("sleep inhibitor mutex poisoned");
                s.active = acquire;
            }
        }

        self.is_active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct MockBlocker {
        calls: Mutex<Vec<&'static str>>,
    }

    impl SleepBlockerBackend for MockBlocker {
        fn acquire(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("acquire");
            Ok(())
        }

        fn release(&self) -> Result<(), String> {
            self.calls.lock().unwrap().push("release");
            Ok(())
        }
    }

    #[test]
    fn transitions_are_idempotent_and_pause_for_power_transitions() {
        let mock = Arc::new(MockBlocker::default());
        let inhibitor = SleepInhibitor::new(mock.clone());

        assert!(!inhibitor.is_active());
        assert!(inhibitor.set_desired(true));
        assert!(inhibitor.set_desired(true)); // duplicate acquire suppressed
        assert_eq!(*mock.calls.lock().unwrap(), vec!["acquire"]);

        // Pause around Sleep/Hibernate.
        assert!(!inhibitor.set_power_transition(true));
        assert!(!inhibitor.set_power_transition(true)); // duplicate release suppressed
        assert_eq!(*mock.calls.lock().unwrap(), vec!["acquire", "release"]);

        // Resume after cancelled/failed power transition.
        assert!(inhibitor.set_power_transition(false));
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec!["acquire", "release", "acquire"]
        );

        inhibitor.dispose();
        inhibitor.dispose();
        assert!(!inhibitor.is_active());
        assert_eq!(
            *mock.calls.lock().unwrap(),
            vec!["acquire", "release", "acquire", "release"]
        );
    }
}
