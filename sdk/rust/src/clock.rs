//! The time that the subsystems of a robot share, and how good it is.
use crate::error::Result;
use crate::library::{self, RawClockSnapshot};

/// What keeps the shared time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockSource {
    /// The system clock of this host, without synchronization.
    LocalUnsynced,
    /// The system clock of this host.
    LocalSystem,
    /// PTP with timestamps of the kernel.
    SoftwarePtp,
    /// PTP with timestamps of the network device.
    HardwarePtp,
    /// The synchronization of R2Kernel, without PTP.
    Logical,
    /// The synchronization of R2Kernel with timestamps of the network device.
    LogicalHardware,
    /// A source that this SDK does not know.
    Unknown,
}

impl ClockSource {
    /// `R2KERNEL_CLOCK_SOURCE_*` of the C interface.
    fn from_code(code: u8) -> Self {
        [Self::LocalUnsynced, Self::LocalSystem, Self::SoftwarePtp, Self::HardwarePtp, Self::Logical, Self::LogicalHardware]
            .get(usize::from(code)).copied().unwrap_or(Self::Unknown)
    }

    /// The name in status messages of Control.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalUnsynced => "local_unsynced",
            Self::LocalSystem => "local_system",
            Self::SoftwarePtp => "software_ptp",
            Self::HardwarePtp => "hardware_ptp",
            Self::Logical => "r2kernel_logical",
            Self::LogicalHardware => "r2kernel_logical_hw",
            Self::Unknown => "unknown",
        }
    }

    /// The code that [`library::clock_configure`] takes for a source of Control.
    pub(crate) fn code_of(name: &str) -> u8 {
        (0..6).find(|code| Self::from_code(*code).as_str() == name).unwrap_or(0)
    }
}

/// One reading of the clocks. Times that Control does not know are -1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockSnapshot {
    /// The system clock, which can jump.
    pub realtime_ns: i64,
    /// A clock that never jumps; its zero is unspecified.
    pub monotonic_ns: i64,
    /// The shared time, as [`Context::now_ns`](crate::Context::now_ns).
    pub logical_ns: i64,
    /// The shared time minus the system clock.
    pub offset_ns: i64,
    /// Round trip of the last synchronization message.
    pub rtt_ns: i64,
    /// Largest expected error of the shared time.
    pub uncertainty_ns: i64,
    /// What keeps the shared time.
    pub source: ClockSource,
    /// The synchronization settled.
    pub stable: bool,
    /// Times of other hosts can be compared directly.
    pub accepted_for_one_way: bool,
}

impl ClockSnapshot {
    pub(crate) fn read() -> Result<Self> {
        let RawClockSnapshot {
            realtime_ns, monotonic_ns, logical_ns, offset_ns, rtt_ns, uncertainty_ns, source, stable,
            accepted_for_one_way, reserved: _,
        } = library::clock_snapshot()?;
        Ok(Self {
            realtime_ns, monotonic_ns, logical_ns, offset_ns, rtt_ns, uncertainty_ns,
            source: ClockSource::from_code(source), stable: stable != 0, accepted_for_one_way: accepted_for_one_way != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_have_the_codes_of_the_library() {
        for (code, name) in ["local_unsynced", "local_system", "software_ptp", "hardware_ptp", "r2kernel_logical",
            "r2kernel_logical_hw"].into_iter().enumerate() {
            assert_eq!(ClockSource::from_code(code as u8).as_str(), name);
            assert_eq!(ClockSource::code_of(name), code as u8);
        }
        assert_eq!((ClockSource::from_code(9), ClockSource::code_of("sundial")), (ClockSource::Unknown, 0));
    }

    #[test]
    fn a_snapshot_has_the_shared_time() {
        let before = library::clock_now_ns();
        let snapshot = ClockSnapshot::read().unwrap();
        assert!((before..=library::clock_now_ns()).contains(&snapshot.logical_ns), "{snapshot:?}");
        assert!(snapshot.monotonic_ns > 0 && snapshot.realtime_ns > 0);
    }
}
