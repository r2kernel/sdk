//! When a request may run, and what its provider reports about the execution.
use std::time::Duration;

use crate::error::{Error, Result};
use crate::library::{clock_now_ns, RequestEnvelope, ResponseEnvelope};

/// What the provider does with a request that starts later than allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LatePolicy {
    /// Do not execute it, and say so.
    Drop,
    /// Refuse it.
    Reject,
    /// Execute it at once.
    #[default]
    ExecuteImmediately,
}

impl LatePolicy {
    /// The name in contracts, such as `execute_immediately`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drop => "drop",
            Self::Reject => "reject",
            Self::ExecuteImmediately => "execute_immediately",
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        [Self::Drop, Self::Reject, Self::ExecuteImmediately].get(usize::from(code)).copied()
    }
}

/// Whether an endpoint takes requests that carry timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum TimingSupport {
    /// Refuses a request with timing.
    #[default]
    None,
    /// Takes both.
    Optional,
    /// Refuses a request without timing.
    Required,
}

impl TimingSupport {
    /// The name in contracts, such as `optional`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Optional => "optional",
            Self::Required => "required",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        [Self::None, Self::Optional, Self::Required].into_iter().find(|support| support.as_str() == text)
            .ok_or_else(|| Error::Contract(format!("timing_support must be one of none|optional|required, not '{text}'")))
    }

    /// Refuses a request whose timing does not fit the endpoint.
    pub(crate) fn check(
        self, kind: &str, name: &str, timing: Option<&TimedRequest>, period_ms: f32, deadline_ms: f32,
    ) -> Result<()> {
        let refuse = |reason: &str| Err(Error::Contract(format!("{kind} '{name}' {reason}")));
        if self == Self::None && timing.is_some() {
            return refuse("does not accept timed requests");
        }
        if timing.is_some_and(TimedRequest::is_expired) {
            return refuse("rejected an expired timed request");
        }
        match (self, kind) {
            // A Control request always carries its period and deadline.
            (Self::Required, "control") if period_ms <= 0.0 || deadline_ms <= 0.0 => {
                refuse("requires positive period_ms and deadline_ms")
            }
            (Self::Required, "control") => Ok(()),
            (Self::Required, _) if timing.is_none() => refuse("requires timing metadata"),
            _ => Ok(()),
        }
    }
}

/// The timing a caller sends with one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RequestTiming {
    /// When the content was measured or computed; `None` means when it is sent.
    pub generated_at_sync_ns: Option<i64>,
    /// Time from sending to the intended execution.
    pub execute_after: Duration,
    /// How long the content may be used, counted from its generation.
    pub valid_for: Option<Duration>,
    /// From 0 to 255; 128 by default.
    pub priority: u8,
    /// What the provider does when it is later than `max_lateness`.
    pub late_policy: LatePolicy,
    /// How late the execution may start; one millisecond by default.
    pub max_lateness: Duration,
}

impl Default for RequestTiming {
    fn default() -> Self {
        Self {
            generated_at_sync_ns: None,
            execute_after: Duration::ZERO,
            valid_for: None,
            priority: 128,
            late_policy: LatePolicy::default(),
            max_lateness: Duration::from_millis(1),
        }
    }
}

impl RequestTiming {
    /// Execution at once, with no validity limit.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets when the content was measured or computed.
    pub fn generated_at(mut self, sync_ns: i64) -> Self {
        self.generated_at_sync_ns = Some(sync_ns);
        self
    }

    /// Sets the time from sending to the intended execution.
    pub fn execute_after(mut self, delay: Duration) -> Self {
        self.execute_after = delay;
        self
    }

    /// Sets how long the content may be used.
    pub fn valid_for(mut self, duration: Duration) -> Self {
        self.valid_for = Some(duration);
        self
    }

    /// Sets the priority.
    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    /// Sets what the provider does when it is too late.
    pub fn late_policy(mut self, policy: LatePolicy) -> Self {
        self.late_policy = policy;
        self
    }

    /// Sets how late the execution may start.
    pub fn max_lateness(mut self, duration: Duration) -> Self {
        self.max_lateness = duration;
        self
    }

    /// `payload` in its envelope, sent now. An expired request is not sent.
    pub(crate) fn wrap(&self, name: &str, payload: &[u8]) -> Result<Vec<u8>> {
        let sent = clock_now_ns();
        let generated = self.generated_at_sync_ns.unwrap_or(sent);
        let valid_until = self.valid_for.map_or(0, |duration| generated.saturating_add(nanoseconds(duration)));
        if self.valid_for.is_some() && sent > valid_until {
            return Err(Error::refused("expired_timed_request",
                format!("'{name}' rejected an expired timed request before transmission")));
        }
        Ok(RequestEnvelope {
            request_id: request_id()?,
            generated_at_sync_ns: generated,
            sent_at_sync_ns: sent,
            execute_at_sync_ns: sent.saturating_add(nanoseconds(self.execute_after)),
            valid_until_sync_ns: valid_until,
            max_lateness_ns: nanoseconds(self.max_lateness),
            priority: u16::from(self.priority),
            late_policy: self.late_policy as u8,
        }.encode(payload)?)
    }
}

/// Period and deadline of a Control call, with optional request timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Timing {
    /// Time between two calls of one cycle; zero for a single call.
    pub period: Duration,
    /// Longest duration of the whole call, including its preparation.
    pub deadline: Duration,
    /// Scheduling priority from 0 to 255.
    pub priority: Option<u8>,
    /// Timing that is sent with the request.
    pub request: Option<RequestTiming>,
}

impl Timing {
    /// A call every `period` that may take up to `deadline`.
    pub const fn new(period: Duration, deadline: Duration) -> Self {
        Self { period, deadline, priority: None, request: None }
    }

    /// Sets the scheduling priority.
    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = Some(priority);
        self
    }

    /// Sends `timing` with the request, as an endpoint may require.
    pub fn request(mut self, timing: RequestTiming) -> Self {
        self.request = Some(timing);
        self
    }

    /// Sends the request with a validity limit, counted from now.
    pub fn valid_for(self, duration: Duration) -> Self {
        let timing = self.request.unwrap_or_default().valid_for(duration);
        self.request(timing)
    }
}

/// Time limit of a Procedure or Operation call, with optional request timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallOptions {
    /// How long the whole call may take.
    pub timeout: Duration,
    /// Timing that is sent with the request.
    pub request: Option<RequestTiming>,
}

impl CallOptions {
    /// A call that may take up to `timeout`.
    pub fn new(timeout: Duration) -> Self {
        Self { timeout, request: None }
    }

    /// Sends `timing` with the request.
    pub fn request(mut self, timing: RequestTiming) -> Self {
        self.request = Some(timing);
        self
    }
}

impl From<Duration> for CallOptions {
    fn from(timeout: Duration) -> Self {
        Self::new(timeout)
    }
}

/// The timing a provider received with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimedRequest {
    /// Identifies the request.
    pub request_id: u64,
    /// When the content was measured or computed.
    pub generated_at_sync_ns: i64,
    /// When the caller sent the request.
    pub sent_at_sync_ns: i64,
    /// When the request should be executed.
    pub execute_at_sync_ns: i64,
    /// After this time the content must not be used.
    pub valid_until_sync_ns: Option<i64>,
    /// How late the execution may start.
    pub max_lateness_ns: i64,
    /// From 0 to 255.
    pub priority: u16,
    /// What to do when the execution would start later.
    pub late_policy: LatePolicy,
}

impl TimedRequest {
    /// The timing and the content of a request, or `None` without an envelope.
    /// A damaged envelope is an error: its bytes must never be read as content.
    pub(crate) fn unwrap(payload: &[u8]) -> Result<Option<(Self, Vec<u8>)>> {
        if !payload.starts_with(b"SDTR") {
            return Ok(None);
        }
        let (envelope, content) = RequestEnvelope::decode(payload)?;
        let late_policy = LatePolicy::from_code(envelope.late_policy)
            .ok_or_else(|| Error::Codec(format!("unknown late_policy wire code {}", envelope.late_policy)))?;
        Ok(Some((Self {
            request_id: envelope.request_id,
            generated_at_sync_ns: envelope.generated_at_sync_ns,
            sent_at_sync_ns: envelope.sent_at_sync_ns,
            execute_at_sync_ns: envelope.execute_at_sync_ns,
            valid_until_sync_ns: Some(envelope.valid_until_sync_ns).filter(|limit| *limit > 0),
            max_lateness_ns: envelope.max_lateness_ns,
            priority: envelope.priority,
            late_policy,
        }, content)))
    }

    /// Whether the content must not be used any more.
    pub fn is_expired(&self) -> bool {
        self.valid_until_sync_ns.is_some_and(|limit| clock_now_ns() > limit)
    }

    /// `content` as the answer of a request that was executed just now.
    pub(crate) fn answer(&self, received_at_sync_ns: i64, content: &[u8]) -> Result<Vec<u8>> {
        let completed = clock_now_ns();
        let scheduled = if self.execute_at_sync_ns > 0 { self.execute_at_sync_ns } else { received_at_sync_ns };
        let lateness = completed.saturating_sub(scheduled).max(0);
        Ok(ResponseEnvelope {
            request_id: self.request_id,
            responded_at_sync_ns: completed,
            accepted_at_sync_ns: received_at_sync_ns,
            scheduled_for_sync_ns: scheduled,
            dispatched_at_sync_ns: received_at_sync_ns,
            sampled_at_sync_ns: 0,
            completed_at_sync_ns: completed,
            lateness_ns: lateness,
            status_code: 0,
            final_status: u8::from(lateness > 0),
        }.encode(content)?)
    }
}

/// How the provider executed a timed request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExecutionReport {
    /// When the provider accepted the request.
    pub accepted_at_sync_ns: i64,
    /// When it should have been executed.
    pub scheduled_for_sync_ns: i64,
    /// When its handler was called.
    pub dispatched_at_sync_ns: i64,
    /// When the execution ended.
    pub completed_at_sync_ns: i64,
    /// When the answer was sent.
    pub responded_at_sync_ns: i64,
    /// Time between the intended execution and its end, or 0.
    pub lateness_ns: i64,
    /// 0 when the provider executed it.
    pub status_code: i32,
    /// `executed`, `executed_late`, `dropped`, `rejected`, `canceled` or `failed`.
    pub final_status: &'static str,
}

impl ExecutionReport {
    /// The report and the content of an answer, or `None` when it has no envelope.
    pub(crate) fn unwrap(payload: &[u8]) -> Option<(Self, Vec<u8>)> {
        let (envelope, content) = ResponseEnvelope::decode(payload).ok()?;
        Some((Self {
            accepted_at_sync_ns: envelope.accepted_at_sync_ns,
            scheduled_for_sync_ns: envelope.scheduled_for_sync_ns,
            dispatched_at_sync_ns: envelope.dispatched_at_sync_ns,
            completed_at_sync_ns: envelope.completed_at_sync_ns,
            responded_at_sync_ns: envelope.responded_at_sync_ns,
            lateness_ns: envelope.lateness_ns,
            status_code: envelope.status_code,
            final_status: match envelope.final_status {
                0 => "executed",
                1 => "executed_late",
                2 => "dropped",
                3 => "rejected",
                5 => "canceled",
                _ => "failed",
            },
        }, content))
    }
}

fn nanoseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

fn request_id() -> Result<u64> {
    Ok(u64::from_str_radix(&crate::hex::random()?[..16], 16).expect("16 hexadecimal digits"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_keeps_its_timing_and_an_answer_reports_the_execution() {
        let timing = RequestTiming::new().valid_for(Duration::from_secs(5)).late_policy(LatePolicy::Reject).priority(7);
        let wire = timing.wrap("cycle", b"content").unwrap();
        let (received, content) = TimedRequest::unwrap(&wire).unwrap().unwrap();
        assert_eq!(content, b"content");
        assert_eq!((received.priority, received.late_policy, received.max_lateness_ns), (7, LatePolicy::Reject, 1_000_000));
        assert_eq!(received.valid_until_sync_ns, Some(received.generated_at_sync_ns + 5_000_000_000));
        assert!(!received.is_expired());
        let answer = received.answer(clock_now_ns(), b"done").unwrap();
        let (report, content) = ExecutionReport::unwrap(&answer).unwrap();
        assert_eq!((content.as_slice(), report.status_code), (&b"done"[..], 0));
        assert_eq!(report.final_status, if report.lateness_ns > 0 { "executed_late" } else { "executed" });
        assert!(ExecutionReport::unwrap(b"plain").is_none());
    }

    #[test]
    fn an_expired_request_is_not_sent_and_not_accepted() {
        let old = RequestTiming::new().generated_at(clock_now_ns() - 2_000_000_000);
        let error = old.valid_for(Duration::from_secs(1)).wrap("cycle", b"").unwrap_err();
        assert_eq!(error.code(), Some("expired_timed_request"));
        let (mut received, _) = TimedRequest::unwrap(&old.wrap("cycle", b"").unwrap()).unwrap().unwrap();
        received.valid_until_sync_ns = Some(1);
        let error = TimingSupport::Optional.check("control", "cycle", Some(&received), 1.0, 1.0).unwrap_err();
        assert_eq!(error.to_string(), "control 'cycle' rejected an expired timed request");
    }

    #[test]
    fn a_damaged_envelope_is_never_read_as_content() {
        let wire = RequestTiming::new().wrap("cycle", b"content").unwrap();
        assert!(TimedRequest::unwrap(&wire[..12]).is_err());
        for code in [3, 0xfe] {
            // The library refuses to write such a code; byte 6 holds it.
            let mut forged = wire.clone();
            forged[6] = code;
            assert!(TimedRequest::unwrap(&forged).is_err(), "{code}");
        }
        assert_eq!(TimedRequest::unwrap(b"content").unwrap(), None);
    }

    #[test]
    fn late_policies_have_the_codes_of_the_other_sdks() {
        for (code, name) in [(0, "drop"), (1, "reject"), (2, "execute_immediately")] {
            let policy = LatePolicy::from_code(code).unwrap();
            assert_eq!(policy.as_str(), name);
            let wire = RequestTiming::new().late_policy(policy).wrap("cycle", b"").unwrap();
            assert_eq!((wire[6], TimedRequest::unwrap(&wire).unwrap().unwrap().0.late_policy), (code, policy));
        }
    }

    #[test]
    fn endpoints_refuse_requests_without_the_required_timing() {
        let check = |support: TimingSupport, kind: &str, period: f32| {
            support.check(kind, "x", None, period, 10.0).err().map(|error| error.to_string())
        };
        assert_eq!(check(TimingSupport::Required, "control", 5.0), None);
        assert_eq!(check(TimingSupport::Required, "control", 0.0).unwrap(), "control 'x' requires positive period_ms and deadline_ms");
        assert_eq!(check(TimingSupport::Required, "procedure", 5.0).unwrap(), "procedure 'x' requires timing metadata");
        assert_eq!(check(TimingSupport::Optional, "operation", 0.0), None);
        let wire = RequestTiming::new().wrap("x", b"").unwrap();
        let (timing, _) = TimedRequest::unwrap(&wire).unwrap().unwrap();
        let error = TimingSupport::None.check("procedure", "x", Some(&timing), 0.0, 1.0).unwrap_err();
        assert_eq!(error.to_string(), "procedure 'x' does not accept timed requests");
    }
}
