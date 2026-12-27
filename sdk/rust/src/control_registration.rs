//! Keeps a running subsystem registered with Control across a Control restart.
//! Cold control plane: runs on the subsystem's upkeep thread
//! (runtime_upkeep.rs) once per `STATUS_PERIOD`, never in an Event call.
//!
//! Every status update must be accepted by Control. When it is not (Control
//! unreachable, restarted, registration gone), the subsystem registers again
//! with its unchanged session, PID, resource lease and notify endpoint,
//! publishes its full status and requests its Event publications, Event
//! subscriptions and Control handler again. Control verifies the lease with
//! the resource broker.
//!
//! Attempts back off: the first runs in the status update that found the
//! failure, the next ones `RETRY_INITIAL` later, doubling up to `RETRY_MAX`.
//! An explicit permanent refusal stops retries until the subsystem restarts.
//!
//! The first registration follows `start_limits.rs`.

use std::time::{Duration, Instant};

use crate::control::PermanentRegistrationRefusal;
use crate::ClientResult;

/// The upkeep thread sends one status update per this period (runtime_upkeep.rs).
pub const STATUS_PERIOD: Duration = Duration::from_secs(1);
pub const RETRY_INITIAL: Duration = Duration::from_secs(1);
pub const RETRY_MAX: Duration = Duration::from_secs(4);

/// Status outcome tracking and bounded re-registration backoff (no I/O).
#[derive(Debug, Default)]
pub enum ControlRegistrationKeeper {
    #[default]
    Registered,
    Waiting { lost_since: Instant, attempts: u32, next_attempt: Instant, retry: Duration },
    PermanentlyRefused,
}

impl ControlRegistrationKeeper {
    #[cfg(test)]
    pub fn registration_lost(&self) -> bool {
        !matches!(self, Self::Registered)
    }

    /// One status update at `now`. Keep the registration error typed so only
    /// an explicit permanent refusal ends recovery.
    pub fn heartbeat(
        &mut self,
        now: Instant,
        clock: impl Fn() -> Instant,
        send_status: impl FnOnce() -> Option<String>,
        register_again: impl FnOnce() -> ClientResult<()>,
        log: impl Fn(bool, &str),
    ) {
        let (lost_since, attempts, delay) = match *self {
            Self::Registered => {
                let Some(failure) = send_status() else { return };
                log(true, &format!("Heartbeat not accepted ({failure}); registering with Control again"));
                (now, 1, RETRY_INITIAL)
            }
            Self::Waiting { lost_since, attempts, next_attempt, retry } if now >= next_attempt => {
                (lost_since, attempts + 1, retry)
            }
            Self::Waiting { .. } | Self::PermanentlyRefused => return,
        };
        let result = register_again();
        let finished = clock();
        let elapsed = finished.saturating_duration_since(lost_since).as_secs_f64();
        match result {
            Ok(()) => {
                *self = Self::Registered;
                log(false, &format!(
                    "Registered with Control again after {elapsed:.1}s ({attempts} attempt(s))"));
            }
            Err(failure) if failure.is::<PermanentRegistrationRefusal>() => {
                *self = Self::PermanentlyRefused;
                log(true, &format!("{failure}. Fix the cause and restart the subsystem to register again."));
            }
            Err(failure) => {
                *self = Self::Waiting {
                    lost_since, attempts, next_attempt: finished + delay, retry: (delay * 2).min(RETRY_MAX),
                };
                log(true, &format!(
                    "Registration attempt {attempts} failed {elapsed:.1}s after the registration was lost: {failure}; next attempt in {}s",
                    delay.as_secs()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn retries_back_off_to_the_bound_and_every_failure_is_logged() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut keeper = ControlRegistrationKeeper::default();
        let attempts = RefCell::new(Vec::new());
        let logs = RefCell::new(Vec::new());
        while attempts.borrow().len() < 6 {
            keeper.heartbeat(
                now.get(),
                || now.get(),
                || Some("Control unreachable".to_string()),
                || {
                    attempts.borrow_mut().push(now.get());
                    if attempts.borrow().len() < 6 { Err("Control unreachable".into()) } else { Ok(()) }
                },
                |error, message| logs.borrow_mut().push((error, message.to_string())),
            );
            now.set(now.get() + STATUS_PERIOD);
        }
        let attempts = attempts.into_inner();
        let gaps: Vec<u64> = attempts.windows(2).map(|pair| (pair[1] - pair[0]).as_secs()).collect();
        assert_eq!(attempts[0], start);
        assert_eq!(gaps, vec![1, 2, 4, 4, 4]);
        assert!(!keeper.registration_lost());
        let logs = logs.into_inner();
        assert_eq!(logs.iter().filter(|(error, m)| *error && m.starts_with("Registration attempt")).count(), 5);
        assert!(logs.last().is_some_and(|(error, m)| !error && m.starts_with("Registered with Control again")));
    }

    #[test]
    fn accepted_status_never_registers_again() {
        let mut keeper = ControlRegistrationKeeper::default();
        let now = Instant::now();
        keeper.heartbeat(now, || now, || None, || panic!("must not register again"), |_, _| {});
        assert!(!keeper.registration_lost());
    }
}
