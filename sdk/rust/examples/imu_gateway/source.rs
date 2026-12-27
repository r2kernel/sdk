//! The provider side of `api.sensor.imu.source.v1` without any transport.
use std::collections::{HashMap, VecDeque};

use r2kernel::msg::control::v1::ControlCycle;
use r2kernel::msg::core::spatial::v1::{Quaternion, Vector3};
use r2kernel::msg::sensor::imu::v1::{ImuCycleRequest, ImuCycleResponse, ImuSample};
use r2kernel::{Error, Result};

const MAX_SAMPLES: usize = 64;
const HISTORY: usize = 2 * MAX_SAMPLES;

fn invalid(message: impl Into<String>) -> Error {
    Error::refused("invalid_request", message)
}

/// What the device reports. Fields that it does not have stay `None`.
pub struct Measurement {
    pub angular_velocity_radps: Vector3,
    pub linear_acceleration_mps2: Option<Vector3>,
    pub orientation: Option<Quaternion>,
}

/// Recent samples of one sensor within one source session.
pub struct ImuSource {
    session_id: String,
    frame_id: String,
    source_clock: String,
    /// Reported to every consumer while it is not empty.
    pub fault: String,
    last_id: i64,
    samples: VecDeque<ImuSample>,
}

impl ImuSource {
    pub fn new(session_id: String, frame_id: &str, source_clock: &str) -> Self {
        Self {
            session_id,
            frame_id: frame_id.into(),
            source_clock: source_clock.into(),
            fault: String::new(),
            last_id: 0,
            samples: VecDeque::with_capacity(HISTORY),
        }
    }

    pub fn add(&mut self, source_time_ns: i64, measurement: Measurement) -> Result<()> {
        if self.samples.back().is_some_and(|last| source_time_ns <= last.source_time_ns) {
            return Err(invalid("source_time_ns must increase; start a new session after a clock reset"));
        }
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.last_id += 1;
        self.samples.push_back(ImuSample {
            sample_id: self.last_id,
            frame_id: self.frame_id.clone(),
            source_time_ns,
            source_clock: self.source_clock.clone(),
            observed_at_sync_ns: None,
            angular_velocity_radps: measurement.angular_velocity_radps,
            linear_acceleration_mps2: measurement.linear_acceleration_mps2,
            orientation: measurement.orientation,
        });
        Ok(())
    }

    /// Answers one request. The caller has already admitted its cycle.
    pub fn read(&self, request: ImuCycleRequest) -> Result<ImuCycleResponse> {
        let limit = request.max_samples.map_or(MAX_SAMPLES, |samples| MAX_SAMPLES.min(samples as usize));
        if limit < 1 {
            return Err(invalid("max_samples must be at least 1"));
        }
        let is_other_session = match (&request.expected_session_id, request.after_sample_id) {
            (None, Some(_)) => return Err(invalid("after_sample_id needs the session it belongs to")),
            (session, _) => session.as_ref().is_some_and(|session| *session != self.session_id),
        };
        let answer = |status: &str, samples, detail| {
            Ok(ImuCycleResponse {
                cycle: request.cycle.clone(), session_id: self.session_id.clone(), status: status.into(), samples, detail,
            })
        };
        if is_other_session {
            return answer("resync_required", Vec::new(), None);
        }
        if let Some(after) = request.after_sample_id.filter(|after| !(0..=self.last_id).contains(after)) {
            return Err(invalid(format!("after_sample_id {after} is outside this session")));
        }
        if !self.fault.is_empty() {
            return answer("device_error", Vec::new(), Some(self.fault.clone()));
        }
        let samples: Vec<ImuSample> = match request.after_sample_id {
            None => self.samples.back().cloned().into_iter().collect(),
            Some(after) => self.samples.iter().filter(|sample| sample.sample_id > after).take(limit).cloned().collect(),
        };
        answer(if samples.is_empty() { "no_new_sample" } else { "sample_available" }, samples, None)
    }
}

/// Lets every caller's cycle count only once and only forwards. A cycle is
/// consumed when it is admitted, so repeating it never repeats an effect.
#[derive(Default)]
pub struct CycleOrdering {
    last: HashMap<String, (i64, i64)>,
}

impl CycleOrdering {
    pub fn admit(&mut self, caller: &str, cycle: &ControlCycle) -> Result<()> {
        if cycle.generation <= 0 || cycle.sequence <= 0 {
            return Err(invalid("IMU ControlCycle generation and sequence must be positive"));
        }
        if cycle.intent != "sample" || cycle.state_revision != 0 {
            return Err(invalid("imu_cycle takes sample cycles only"));
        }
        let next = (cycle.generation, cycle.sequence);
        if self.last.get(caller).is_some_and(|last| next <= *last) {
            return Err(invalid("ControlCycle must advance; this one is old or repeated"));
        }
        self.last.insert(caller.into(), next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT_REST: Vector3 = Vector3 { x: 0.0, y: 0.0, z: 0.0 };

    fn cycle(sequence: i64) -> ControlCycle {
        ControlCycle { generation: 1, sequence, intent: "sample".into(), state_revision: 0 }
    }

    fn source(samples: i64) -> ImuSource {
        let mut source = ImuSource::new("s1".into(), "imu_link", "simulation");
        for sample in 0..samples {
            add(&mut source, sample).unwrap();
        }
        source
    }

    fn add(source: &mut ImuSource, time: i64) -> Result<()> {
        source.add(time, Measurement { angular_velocity_radps: AT_REST, linear_acceleration_mps2: None, orientation: None })
    }

    fn request(session: Option<&str>, after_sample_id: Option<i64>, max_samples: Option<u32>) -> ImuCycleRequest {
        ImuCycleRequest { cycle: cycle(1), expected_session_id: session.map(Into::into), after_sample_id, max_samples }
    }

    fn read(source: &ImuSource, request: ImuCycleRequest) -> (String, Vec<i64>) {
        let answer = source.read(request).unwrap();
        (answer.status, answer.samples.iter().map(|sample| sample.sample_id).collect())
    }

    #[test]
    fn a_consumer_gets_every_sample_after_its_cursor() {
        assert_eq!(read(&source(0), request(None, None, None)), ("no_new_sample".into(), vec![]));
        assert_eq!(read(&source(3), request(None, None, None)), ("sample_available".into(), vec![3]));
        assert_eq!(read(&source(7), request(Some("s1"), Some(3), None)), ("sample_available".into(), vec![4, 5, 6, 7]));
        assert_eq!(read(&source(7), request(Some("s1"), Some(3), Some(2))).1, [4, 5]);
        assert_eq!(read(&source(100), request(Some("s1"), Some(1), Some(1000))).1.len(), MAX_SAMPLES);
        // The history is limited: the gap in the IDs shows what is gone.
        assert_eq!(read(&source(200), request(Some("s1"), Some(1), None)).1[0], 200 - HISTORY as i64 + 1);
    }

    #[test]
    fn another_session_and_a_fault_are_told_without_samples() {
        let mut source = source(5);
        assert_eq!(read(&source, request(Some("s0"), Some(99), None)), ("resync_required".into(), vec![]));
        assert!(add(&mut source, 4).is_err());
        source.fault = "cable".into();
        let answer = source.read(request(Some("s1"), Some(5), None)).unwrap();
        assert_eq!((answer.status.as_str(), answer.detail.as_deref()), ("device_error", Some("cable")));
    }

    #[test]
    fn a_request_that_cannot_be_right_is_refused() {
        for request in [request(None, Some(1), None), request(Some("s1"), Some(6), None), request(Some("s1"), Some(1), Some(0))] {
            assert!(source(5).read(request).is_err());
        }
    }

    #[test]
    fn a_cycle_counts_once_for_every_caller() {
        let mut ordering = CycleOrdering::default();
        assert!(ordering.admit("a", &cycle(2)).is_ok());
        assert!(ordering.admit("a", &cycle(2)).is_err());
        assert!(ordering.admit("a", &cycle(1)).is_err());
        assert!(ordering.admit("b", &cycle(1)).is_ok());
        assert!(ordering.admit("a", &ControlCycle { generation: 2, ..cycle(1) }).is_ok());
        assert!(ordering.admit("a", &ControlCycle { intent: "command".into(), ..cycle(9) }).is_err());
    }
}
