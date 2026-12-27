//! A Gateway that provides `api.sensor.imu.source.v1` with a simulated sensor.
//! Any number of Components may bind to it, and each receives every sample.
//!
//! ```sh
//! cargo run --release --example imu_gateway -- --manifest examples/imu_gateway/subsystem.yaml
//! ```
mod source;

use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use r2kernel::msg::core::spatial::v1::Vector3;
use r2kernel::msg::sensor::imu::v1::ImuCycleRequest;
use r2kernel::role::Gateway;
use r2kernel::{Call, Context, Error, Options, Result, Subsystem};

use source::{CycleOrdering, ImuSource, Measurement};

const SAMPLE_TIME: Duration = Duration::from_millis(2);

/// What the handler and the thread of the device share.
struct Device {
    source: ImuSource,
    ordering: CycleOrdering,
}

struct ImuGateway {
    device: Arc<Mutex<Device>>,
    is_running: Arc<AtomicBool>,
    reader: Mutex<Option<JoinHandle<()>>>,
}

fn new_session() -> ImuSource {
    let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    ImuSource::new(format!("imu-{}", started.as_nanos()), "imu_link", "simulation")
}

impl ImuGateway {
    fn new() -> Self {
        Self {
            device: Arc::new(Mutex::new(Device { source: new_session(), ordering: CycleOrdering::default() })),
            is_running: Arc::new(AtomicBool::new(false)),
            reader: Mutex::new(None),
        }
    }

    fn start_reader(&self) -> Result<()> {
        // A new session after every start: the clock of the simulation restarts as well.
        // The cycles of the callers go on, so their order is kept.
        self.device.lock().unwrap_or_else(PoisonError::into_inner).source = new_session();
        self.is_running.store(true, Ordering::Release);
        let (device, is_running) = (Arc::clone(&self.device), Arc::clone(&self.is_running));
        let reader = thread::Builder::new().name("imu-reader".into()).spawn(move || read_device(&device, &is_running))
            .map_err(|error| Error::refused("device_error", format!("no thread for the IMU: {error}")))?;
        *self.reader.lock().unwrap_or_else(PoisonError::into_inner) = Some(reader);
        Ok(())
    }

    fn stop_reader(&self) -> Result<()> {
        self.is_running.store(false, Ordering::Release);
        match self.reader.lock().unwrap_or_else(PoisonError::into_inner).take().map(JoinHandle::join) {
            Some(Err(_)) => Err(Error::refused("device_error", "the IMU thread ended early")),
            _ => Ok(()),
        }
    }
}

impl Subsystem for ImuGateway {
    type Role = Gateway;

    fn on_initialize(&self, ctx: &Context<Gateway>) -> Result<()> {
        let device = Arc::clone(&self.device);
        // The contract requires timed requests, so an expired one never gets here.
        ctx.register_control_endpoint("imu_cycle", move |call: &Call<Gateway>, request: ImuCycleRequest| {
            let caller = call.source_subsystem();
            // Several components may be bound here, so ask for this caller's binding.
            // validate_control_authority would refuse all of them: it expects a single owner.
            call.context().bound_control_session("imu", caller)?;
            // Each consumer has its own Control lane, so two of these calls can run at once.
            let device = &mut *device.lock().unwrap_or_else(PoisonError::into_inner);
            device.ordering.admit(caller, &request.cycle)?;
            device.source.read(request)
        })
    }

    fn on_start(&self, _: &Context<Gateway>) -> Result<()> {
        self.start_reader()
    }

    fn on_terminate(&self, _: &Context<Gateway>) -> Result<()> {
        self.stop_reader()
    }

    fn on_reset(&self, _: &Context<Gateway>) -> Result<()> {
        self.stop_reader()
    }
}

/// Stands for the driver of a real sensor. Every sample gets the time at which
/// it was due, not the time at which this thread woke up.
fn read_device(device: &Mutex<Device>, is_running: &AtomicBool) {
    let begun = Instant::now();
    for sample in 0u32.. {
        thread::sleep((SAMPLE_TIME * sample).saturating_sub(begun.elapsed()));
        if !is_running.load(Ordering::Acquire) {
            return;
        }
        let source_time = SAMPLE_TIME * sample;
        // The simulated robot turns by one radian to and fro.
        let turn_rate = std::f64::consts::FRAC_PI_2 * (std::f64::consts::PI * source_time.as_secs_f64()).sin();
        let mut device = device.lock().unwrap_or_else(PoisonError::into_inner);
        let added = device.source.add(source_time.as_nanos() as i64, Measurement {
            angular_velocity_radps: Vector3 { x: 0.0, y: 0.0, z: turn_rate as f32 },
            linear_acceleration_mps2: Some(Vector3 { x: 0.0, y: 0.0, z: 9.81 }),
            orientation: None,
        });
        if let Err(error) = added {
            // Every consumer learns this with its next request.
            device.source.fault = error.to_string();
            return;
        }
    }
}

fn main() -> ExitCode {
    r2kernel::run(Options::from_args("gateway.imu"), ImuGateway::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use r2kernel::msg::control::v1::ControlCycle;
    use r2kernel::msg::sensor::imu::v1::ImuCycleResponse;

    /// Reads samples for a moment, as between a start and a reset, and returns
    /// what a new consumer gets afterwards.
    fn run_for_a_moment(gateway: &ImuGateway) -> ImuCycleResponse {
        gateway.start_reader().unwrap();
        thread::sleep(Duration::from_millis(50));
        gateway.stop_reader().unwrap();
        let cycle = ControlCycle { generation: 1, sequence: 1, intent: "sample".into(), state_revision: 0 };
        let request = ImuCycleRequest { cycle, expected_session_id: None, after_sample_id: None, max_samples: None };
        gateway.device.lock().unwrap().source.read(request).unwrap()
    }

    #[test]
    fn a_start_after_a_reset_begins_a_new_session() {
        let gateway = ImuGateway::new();
        let (first, second) = (run_for_a_moment(&gateway), run_for_a_moment(&gateway));
        for answer in [&first, &second] {
            assert_eq!((answer.status.as_str(), &answer.detail), ("sample_available", &None));
        }
        assert_ne!(first.session_id, second.session_id);
    }
}
