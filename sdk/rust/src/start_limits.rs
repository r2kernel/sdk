//! How patient the requests are with which a subsystem starts.
//!
//! A package can start before Control accepts connections, and Control can ask
//! for a moment while it cleans up an earlier registration. Both end by
//! themselves, so these requests are sent up to 20 times. That takes about two
//! seconds, or longer when Control takes the connection and does not answer. A
//! repeated request replaces the first, because it carries the same session.
use std::fmt;
use std::time::Duration;

use crate::control::RegistrationRetryRefusal;
use crate::ClientResult;

/// No reply came, for example because Control has not started yet. A refusal is
/// a reply.
#[derive(Debug)]
pub(crate) struct NoReply(pub Box<dyn std::error::Error + Send + Sync>);

impl fmt::Display for NoReply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for NoReply {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StartLimits {
    attempts: u32,
    delay: Duration,
    /// How long one request waits for its reply.
    pub request_timeout: Duration,
}

impl StartLimits {
    pub fn from_env() -> Self {
        let read = |name: &str| std::env::var(name).ok();
        Self::parse(
            read("R2KERNEL_STARTUP_RETRY_COUNT").as_deref(),
            read("R2KERNEL_STARTUP_RETRY_DELAY_MS").as_deref(),
            read("R2KERNEL_STARTUP_REQUEST_TIMEOUT_MS").as_deref(),
        )
    }

    /// Unset or unreadable text means the default.
    fn parse(count: Option<&str>, delay: Option<&str>, timeout: Option<&str>) -> Self {
        let milliseconds = |text: Option<&str>, default: f64, least: f64| {
            let value = text.and_then(|text| text.trim().parse::<f64>().ok()).filter(|value| value.is_finite());
            Duration::try_from_secs_f64(value.unwrap_or(default).max(least) / 1000.0).unwrap_or(Duration::MAX)
        };
        Self {
            attempts: count.and_then(|text| text.trim().parse::<i64>().ok())
                .map_or(20, |count| u32::try_from(count.max(1)).unwrap_or(u32::MAX)),
            delay: milliseconds(delay, 100.0, 10.0),
            request_timeout: milliseconds(timeout, 2000.0, 100.0),
        }
    }

    /// Runs `attempt` until it succeeds, fails for good or was tried often
    /// enough. SIGTERM and SIGINT end the wait.
    pub fn retry<T>(&self, mut attempt: impl FnMut() -> ClientResult<T>, log: impl Fn(&str)) -> ClientResult<T> {
        let pause = self.delay.as_millis();
        for number in 1.. {
            let error = match attempt() {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            if number >= self.attempts || crate::subsystem::is_end_requested() {
                return Err(error);
            }
            if let Some(refusal) = error.downcast_ref::<RegistrationRetryRefusal>() {
                log(&format!("Control asked to retry the registration ({}); attempt {} of {} in {pause} ms",
                    refusal.reason, number + 1, self.attempts));
            } else if !error.is::<NoReply>() {
                return Err(error);
            } else if number == 1 {
                log(&format!("No reply from Control yet; up to {} more attempts, {pause} ms apart: {error}",
                    self.attempts - 1));
            }
            std::thread::sleep(self.delay);
        }
        unreachable!("the last attempt returns")
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const QUICK: StartLimits =
        StartLimits { attempts: 4, delay: Duration::from_millis(1), request_timeout: Duration::from_secs(1) };

    fn refusal(reason: &str) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(RegistrationRetryRefusal { reason: reason.into(), message: "wait".into() })
    }

    fn no_reply() -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(NoReply("Control is not there".into()))
    }

    #[test]
    fn limits_have_the_defaults_and_bounds_of_the_other_sdks() {
        let limits = |attempts, delay, timeout| StartLimits {
            attempts, delay: Duration::from_millis(delay), request_timeout: Duration::from_millis(timeout),
        };
        assert_eq!(StartLimits::parse(None, None, None), limits(20, 100, 2000));
        assert_eq!(StartLimits::parse(Some("3"), Some("250"), Some("700")), limits(3, 250, 700));
        assert_eq!(StartLimits::parse(Some("0"), Some("0"), Some("1")), limits(1, 10, 100));
        assert_eq!(StartLimits::parse(Some("-5"), Some("-1"), Some("-1")), limits(1, 10, 100));
        assert_eq!(StartLimits::parse(Some("many"), Some("nan"), Some("")), limits(20, 100, 2000));
    }

    #[test]
    fn a_missing_reply_and_a_busy_control_are_tried_again() {
        let calls = Cell::new(0);
        let logs = RefCell::new(Vec::new());
        let registered = QUICK.retry(|| {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 | 2 => Err(no_reply()),
                3 => Err(refusal("registration_gate_busy")),
                _ => Ok("registered"),
            }
        }, |message| logs.borrow_mut().push(message.to_string()));
        assert_eq!((registered.unwrap(), calls.get()), ("registered", 4));
        // One line for the wait, one for every refusal.
        let logs = logs.into_inner();
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert!(logs[0].contains("Control is not there") && logs[1].contains("registration_gate_busy"), "{logs:?}");
    }

    #[test]
    fn the_last_error_is_returned_after_the_attempts() {
        let calls = Cell::new(0);
        let error = QUICK.retry::<()>(|| {
            calls.set(calls.get() + 1);
            Err(no_reply())
        }, |_| {}).unwrap_err();
        assert_eq!((error.to_string().as_str(), calls.get()), ("Control is not there", 4));
    }

    #[test]
    fn a_refusal_for_good_is_not_tried_again() {
        let calls = Cell::new(0);
        assert!(QUICK.retry::<()>(|| {
            calls.set(calls.get() + 1);
            Err("Control refused the registration: lease mismatch".into())
        }, |_| {}).is_err());
        assert_eq!(calls.get(), 1);
    }
}
