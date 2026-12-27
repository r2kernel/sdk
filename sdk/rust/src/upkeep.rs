//! Keeps the subsystem known to Control: one status per second, the clock, and
//! a new registration after Control lost the old one.
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::control_registration::{ControlRegistrationKeeper, STATUS_PERIOD};
use crate::runtime::{pool_identity, Registration, Runtime};
use crate::sync::lock;
use crate::ClientResult;

const LOG_ID: &str = "Heartbeat";

/// The slower parts of the heartbeat.
pub(crate) struct Periods {
    /// How often a running server checks that Control still knows its route.
    route_check: Duration,
    clock_refresh: Duration,
}

impl Periods {
    pub fn from_env() -> Self {
        let read = |name: &str| period(std::env::var(name).ok().as_deref());
        Self {
            route_check: read("R2KERNEL_CONTROL_REGISTRATION_CHECK_SEC"),
            clock_refresh: read("R2KERNEL_CLOCK_STATUS_REFRESH_SEC"),
        }
    }
}

/// Seconds, at least 1. Unset or unreadable text means 5.
fn period(text: Option<&str>) -> Duration {
    let seconds = text.and_then(|text| text.trim().parse::<f64>().ok()).filter(|seconds| !seconds.is_nan()).unwrap_or(5.0);
    Duration::try_from_secs_f64(seconds.max(1.0)).unwrap_or(Duration::MAX)
}

/// Whether `period` has passed since the last time, which starts again then.
fn is_due(last: &Mutex<Option<Instant>>, period: Duration) -> bool {
    let mut last = lock(last);
    let is_due = last.is_none_or(|last| last.elapsed() >= period);
    if is_due {
        *last = Some(Instant::now());
    }
    is_due
}

#[derive(Default)]
struct Wanted {
    stop: bool,
    /// A status that could not be sent at once.
    now: bool,
}

/// The thread of the heartbeat. Dropping it waits for the step in progress.
pub(crate) struct Upkeep {
    wanted: Arc<(Mutex<Wanted>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl Upkeep {
    pub fn start(name: &str, runtime: Weak<Runtime>) -> std::io::Result<Self> {
        let wanted = Arc::new((Mutex::new(Wanted::default()), Condvar::new()));
        let shared = Arc::clone(&wanted);
        let thread = std::thread::Builder::new().name(format!("r2k-upkeep-{name}")).spawn(move || {
            let (wanted, changed) = &*shared;
            loop {
                let mut state = changed
                    .wait_timeout_while(lock(wanted), STATUS_PERIOD, |wanted| !wanted.stop && !wanted.now)
                    .unwrap_or_else(PoisonError::into_inner).0;
                state.now = false;
                if state.stop {
                    return;
                }
                drop(state);
                let Some(runtime) = runtime.upgrade() else { return };
                runtime.heartbeat();
            }
        })?;
        Ok(Self { wanted, thread: Some(thread) })
    }

    /// Sends the next status without waiting for the period.
    pub fn wake(&self) {
        lock(&self.wanted.0).now = true;
        self.wanted.1.notify_all();
    }
}

impl Drop for Upkeep {
    fn drop(&mut self) {
        lock(&self.wanted.0).stop = true;
        self.wanted.1.notify_all();
        if let Some(thread) = self.thread.take().filter(|thread| thread.thread().id() != std::thread::current().id()) {
            let _ = thread.join();
        }
    }
}

impl Runtime {
    /// One status that Control must accept; otherwise the subsystem registers
    /// again, with growing pauses between the attempts.
    fn heartbeat(&self) {
        // A Control that does not answer is reported by the status below.
        if is_due(&self.clock_refreshed, self.periods.clock_refresh) {
            if let Err(error) = self.orch.refresh_clock_status() {
                self.log.debug(LOG_ID, format!("Clock refresh failed: {error}"));
            }
        }
        {
            let mut registration = lock(&self.registration);
            let mut keeper = std::mem::take(&mut registration.keeper);
            let shared = std::cell::RefCell::new(&mut *registration);
            keeper.heartbeat(
                Instant::now(),
                Instant::now,
                || self.send_status(&shared.borrow()).err().map(|error| error.to_string()),
                || self.register_again(&mut shared.borrow_mut()),
                |error, message| if error { self.log.error(LOG_ID, message) } else { self.log.info(LOG_ID, message) },
            );
            registration.keeper = keeper;
            if !matches!(registration.keeper, ControlRegistrationKeeper::Registered) {
                return;
            }
        }
        self.check_own_route();
    }

    /// Registers with the same session, process, lease and notify endpoint,
    /// then asks for every endpoint again.
    fn register_again(&self, registration: &mut Registration) -> ClientResult<()> {
        let offered = self.orch.register_subsystem(&self.name, Some(&registration.notify_endpoint))?;
        let is_same_pool = registration.info.as_ref().is_some_and(|known| {
            known.topic_buffer_pool_name == offered.topic_buffer_pool_name
                && known.topic_buffer_pool_slot_size == offered.topic_buffer_pool_slot_size
                && known.topic_buffer_pool_slot_count == offered.topic_buffer_pool_slot_count
        }) && registration.pool == pool_identity(&offered.topic_buffer_pool_name);
        self.report_clock(&offered);
        self.send_status(registration)?;
        if let Some(stream) = self.attached_stream() {
            if is_same_pool {
                stream.restore_registrations()?;
            } else if stream.has_registrations()? {
                self.log.error(LOG_ID,
                    "Control serves a different Event shared-memory pool than the one this process mapped; this \
                     process's Event publications and subscriptions cannot be restored until it restarts");
            }
        } else {
            // Nothing uses the old pool yet.
            registration.pool = pool_identity(&offered.topic_buffer_pool_name);
            registration.info = Some(offered);
        }
        match self.handler_registration() {
            Some(handler) => handler.register_again(&self.orch),
            None => Ok(()),
        }
    }

    /// Control may drop the route of a server without the registration.
    fn check_own_route(&self) {
        let Some(handler) = self.handler_registration() else { return };
        // A server that just started was registered a moment ago.
        let is_new = lock(&self.route_checked).is_none();
        if !is_due(&self.route_checked, self.periods.route_check) || is_new {
            return;
        }
        match self.orch.has_control_route(&self.name) {
            Ok(true) => {}
            Ok(false) => match handler.register_again(&self.orch) {
                Ok(()) => self.log.info(LOG_ID, "Control handler re-registered with control backend"),
                Err(error) => self.log.debug(LOG_ID, format!("Control re-registration failed: {error}")),
            },
            Err(error) => self.log.debug(LOG_ID, format!("Control route check failed: {error}")),
        }
    }

    /// Reports a changed state at once. When that is not possible the next
    /// heartbeat carries it.
    pub(crate) fn send_lifecycle_status(&self) {
        if !self.has_session() {
            return;
        }
        let state = self.state();
        let registration = match self.registration.try_lock() {
            Ok(registration) => registration,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.wake_upkeep();
                return self.log.info(LOG_ID, format!(
                    "Lifecycle status {state} is left to the next heartbeat: a registration with Control is in progress"));
            }
        };
        match registration.keeper {
            ControlRegistrationKeeper::PermanentlyRefused => {}
            ControlRegistrationKeeper::Waiting { .. } => self.log.info(LOG_ID, format!(
                "Lifecycle status {state} is left to the next heartbeat: the registration with Control is being restored")),
            ControlRegistrationKeeper::Registered => {
                if let Err(failure) = self.send_status(&registration) {
                    self.log.error(LOG_ID, format!(
                        "Lifecycle status {state} not accepted ({failure}); the next heartbeat registers again if Control \
                         lost the registration"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_are_read_like_in_python() {
        for (text, seconds) in [(None, 5.0), (Some("0.2"), 1.0), (Some(" 2.5 "), 2.5), (Some("often"), 5.0), (Some("nan"), 5.0)] {
            assert_eq!(period(text), Duration::from_secs_f64(seconds), "{text:?}");
        }
        assert_eq!(period(Some("inf")), Duration::MAX);
    }
}
