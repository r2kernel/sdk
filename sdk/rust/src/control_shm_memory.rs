//! Bounded, connection-owned local Control SHM. No named Linux objects or replay.
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::{Arc, Mutex};

use crate::shared_region::{new_region_token, page_size, SharedRegion, PAYLOAD_OFFSET};
use serde::Serialize;
use serde_json::Value;

use crate::ClientResult;

#[derive(Debug)]
struct RecordedFailure(String);
impl std::fmt::Display for RecordedFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for RecordedFailure {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Limits {
    pub min_region_bytes: usize,
    pub max_region_bytes: usize,
    pub max_channels: usize,
    pub max_owned_bytes: usize,
    pub max_mapped_bytes: usize,
}

impl Limits {
    pub fn negotiate(value: &Value) -> ClientResult<Self> {
        if value["control_local_payload_policy"] != "forwarded_shm_v5"
            || value["control_local_protocol"] != "binary_shm_v5"
        {
            return Err("local Control requires forwarded_shm_v5 / binary_shm_v5; upgrade runtime and SDK together".into());
        }
        let get = |key: &str| -> ClientResult<usize> {
            let number = value[key]
                .as_u64()
                .ok_or_else(|| format!("missing Control SHM limit: {key}"))?;
            Ok(usize::try_from(number)?)
        };
        let limits = Self {
            min_region_bytes: get("control_shm_min_region_bytes")?,
            max_region_bytes: get("control_shared_buffer_slot_size")?,
            max_channels: get("control_shm_max_channels")?,
            max_owned_bytes: get("control_shm_max_owned_bytes")?,
            max_mapped_bytes: get("control_shm_max_mapped_bytes")?,
        };
        if limits.min_region_bytes < 4096
            || limits.max_region_bytes < limits.min_region_bytes
            || limits.max_region_bytes > 16 * 1024 * 1024
            || limits.max_channels == 0
            || limits.max_owned_bytes < limits.max_region_bytes
            || limits.max_mapped_bytes < limits.max_region_bytes
        {
            return Err("invalid Control SHM resource limits".into());
        }
        Ok(limits)
    }
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Counters {
    pub active_channels: usize,
    pub peak_channels: usize,
    pub channels_opened: usize,
    pub channels_closed: usize,
    pub owned_bytes: usize,
    pub peak_owned_bytes: usize,
    pub mapped_bytes: usize,
    pub peak_mapped_bytes: usize,
    pub regions_created: usize,
    pub region_reuses: usize,
    pub region_resizes: usize,
    pub mapping_opens: usize,
    pub mapping_reuses: usize,
    pub mapping_closes: usize,
    pub payload_reads: usize,
    pub payload_writes: usize,
    pub payload_bytes_read: usize,
    pub payload_bytes_written: usize,
    pub fd_sent: usize,
    pub fd_received: usize,
    pub capacity_errors: usize,
    pub protocol_errors: usize,
    pub io_errors: usize,
    /// Automatic re-preparations of a prepared lane after a late or
    /// peer-closed exchange that succeeded / failed.
    pub prepared_lane_recoveries: usize,
    pub prepared_lane_recovery_failures: usize,
}

#[derive(Debug)]
pub(crate) struct Metrics {
    pub limits: Limits,
    counters: Mutex<Counters>,
}

impl Metrics {
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            counters: Mutex::new(Counters::default()),
        })
    }
    pub fn update(&self, update: impl FnOnce(&mut Counters)) {
        update(
            &mut self
                .counters
                .lock()
                .expect("Control SHM accounting lock poisoned"),
        );
    }
    pub fn record_error(&self, error: &(dyn std::error::Error + 'static)) {
        if error.is::<RecordedFailure>() {
            return;
        }
        self.update(|counts| {
            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                !matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput
                )
            }) {
                counts.io_errors += 1;
            } else {
                counts.protocol_errors += 1;
            }
        });
    }
    fn reserve(&self, size: usize, owned: bool) -> ClientResult<()> {
        let mut counts = self
            .counters
            .lock()
            .map_err(|_| "Control SHM accounting lock poisoned")?;
        let current = if owned {
            counts.owned_bytes
        } else {
            counts.mapped_bytes
        };
        let maximum = if owned {
            self.limits.max_owned_bytes
        } else {
            self.limits.max_mapped_bytes
        };
        if size > maximum || current > maximum - size {
            counts.capacity_errors += 1;
            return Err(Box::new(RecordedFailure(
                "Control SHM byte budget exceeded".into(),
            )));
        }
        if owned {
            counts.owned_bytes += size;
            counts.peak_owned_bytes = counts.peak_owned_bytes.max(counts.owned_bytes);
        } else {
            counts.mapped_bytes += size;
            counts.peak_mapped_bytes = counts.peak_mapped_bytes.max(counts.mapped_bytes);
        }
        Ok(())
    }
    fn release(&self, size: usize, owned: bool) {
        self.update(|counts| {
            if owned {
                counts.owned_bytes -= size;
            } else {
                counts.mapped_bytes -= size;
                counts.mapping_closes += 1;
            }
        });
    }
    pub fn snapshot(&self) -> Value {
        let counts = self
            .counters
            .lock()
            .expect("Control SHM accounting lock poisoned");
        let mut output = serde_json::to_value(&*counts).expect("serializable Control SHM counters");
        output["event"] = "control_shm_summary".into();
        output["runtime"] = "rust_sdk".into();
        output["policy"] = "forwarded_shm_v5".into();
        output["mode"] = "forwarded_shm_v5".into();
        output["limits"] =
            serde_json::to_value(&self.limits).expect("serializable Control SHM limits");
        output
    }
}

impl Drop for Metrics {
    fn drop(&mut self) {
        if std::env::var("R2KERNEL_CONTROL_SHM_METRICS").as_deref() == Ok("1") {
            eprintln!("{}", self.snapshot());
        }
    }
}

struct Region {
    memory: SharedRegion,
    metrics: Arc<Metrics>,
    owned: bool,
}
impl Drop for Region {
    fn drop(&mut self) {
        self.metrics.release(self.memory.size(), self.owned);
    }
}

pub(crate) struct ConnectionMemory {
    metrics: Arc<Metrics>,
    outgoing: Option<Region>,
    incoming: Option<Region>,
    outgoing_token: String,
    incoming_token: String,
    outgoing_limit: Option<usize>,
    incoming_limit: Option<usize>,
}

impl ConnectionMemory {
    pub fn new(metrics: Arc<Metrics>) -> ClientResult<Self> {
        {
            let mut counts = metrics
                .counters
                .lock()
                .map_err(|_| "Control SHM accounting lock poisoned")?;
            if counts.active_channels >= metrics.limits.max_channels {
                counts.capacity_errors += 1;
                return Err(Box::new(RecordedFailure(
                    "Control SHM channel limit exceeded".into(),
                )));
            }
            counts.active_channels += 1;
            counts.channels_opened += 1;
            counts.peak_channels = counts.peak_channels.max(counts.active_channels);
        }
        Ok(Self {
            metrics,
            outgoing: None,
            incoming: None,
            outgoing_token: String::new(),
            incoming_token: String::new(),
            outgoing_limit: None,
            incoming_limit: None,
        })
    }
    /// Allocate, prefault and lock the owner region before publishing its lease.
    pub fn prepare_outgoing(&mut self, payload_capacity: usize) -> ClientResult<()> {
        if self.outgoing.is_some() || payload_capacity > self.metrics.limits.max_region_bytes - PAYLOAD_OFFSET {
            return Err("Control preparation requires a fresh region and a valid payload capacity".into());
        }
        let required = self.metrics.limits.min_region_bytes.max(payload_capacity + PAYLOAD_OFFSET);
        let capacity = required.next_multiple_of(page_size()?);
        if capacity > self.metrics.limits.max_region_bytes {
            return Err("Control preparation exceeds region capacity".into());
        }
        let token = new_region_token()?;
        self.metrics.reserve(capacity, true)?;
        let memory = (|| {
            let mut memory = SharedRegion::create(capacity)?;
            memory.lock_memory()?;
            memory.write_payload(&[])?;
            Ok::<_, std::io::Error>(memory)
        })();
        let memory = match memory {
            Ok(memory) => memory,
            Err(error) => {
                self.metrics.release(capacity, true);
                return Err(error.into());
            }
        };
        self.outgoing = Some(Region { memory, metrics: Arc::clone(&self.metrics), owned: true });
        self.outgoing_token = token;
        self.outgoing_limit = Some(payload_capacity);
        self.metrics.update(|counts| counts.regions_created += 1);
        Ok(())
    }

    /// Install the zero-length preparation lease, then lock the receiving map.
    pub fn prepare_incoming(
        &mut self, token: String, capacity: usize, descriptor: Option<OwnedFd>,
        payload_capacity: usize,
    ) -> ClientResult<()> {
        if self.incoming.is_some() || descriptor.is_none() || payload_capacity > capacity.saturating_sub(PAYLOAD_OFFSET) {
            return Err("Control preparation requires a fresh response mapping with declared capacity".into());
        }
        self.read(token, capacity, 0, descriptor)?;
        self.incoming.as_mut().expect("installed preparation mapping").memory.lock_memory()?;
        self.incoming_limit = Some(payload_capacity);
        Ok(())
    }
    pub fn write(&mut self, payload: &[u8]) -> ClientResult<bool> {
        if self.outgoing_limit.is_some_and(|limit| payload.len() > limit) {
            return Err("prepared Control request/response exceeds declared payload capacity".into());
        }
        let limits = &self.metrics.limits;
        if payload.len() > limits.max_region_bytes - PAYLOAD_OFFSET {
            self.metrics.update(|counts| counts.capacity_errors += 1);
            return Err(Box::new(RecordedFailure(
                "Control SHM payload exceeds region capacity".into(),
            )));
        }
        let previous = self
            .outgoing
            .as_ref()
            .map_or(0, |region| region.memory.size());
        let changed = previous < payload.len() + PAYLOAD_OFFSET;
        if changed {
            let required = limits
                .min_region_bytes
                .max(payload.len() + PAYLOAD_OFFSET)
                .max(previous * 2);
            let capacity = required.next_multiple_of(page_size()?).min(limits.max_region_bytes);
            let token = new_region_token()?;
            self.metrics.reserve(capacity, true)?;
            let memory = match SharedRegion::create(capacity) {
                Ok(memory) => memory,
                Err(error) => {
                    self.metrics.release(capacity, true);
                    return Err(error.into());
                }
            };
            self.outgoing = Some(Region {
                memory,
                metrics: Arc::clone(&self.metrics),
                owned: true,
            });
            self.outgoing_token = token;
            self.metrics.update(|counts| {
                counts.regions_created += 1;
                counts.region_resizes += usize::from(previous > 0);
            });
        } else {
            self.metrics.update(|counts| counts.region_reuses += 1);
        }
        self.outgoing
            .as_mut()
            .expect("allocated outgoing region")
            .memory
            .write_payload(payload)?;
        self.metrics.update(|counts| {
            counts.payload_writes += 1;
            counts.payload_bytes_written += payload.len();
        });
        Ok(changed)
    }
    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.outgoing
            .as_ref()
            .expect("allocated outgoing region")
            .memory
            .descriptor()
    }
    pub fn token(&self) -> &str {
        &self.outgoing_token
    }
    pub fn capacity(&self) -> usize {
        self.outgoing
            .as_ref()
            .expect("allocated outgoing region")
            .memory
            .size()
    }
    pub fn read(
        &mut self,
        token: impl AsRef<str>,
        capacity: usize,
        length: usize,
        descriptor: Option<OwnedFd>,
    ) -> ClientResult<Vec<u8>> {
        let token = token.as_ref();
        if self.incoming_limit.is_some() && (self.incoming_token != token || descriptor.is_some()
            || self.incoming_limit.is_some_and(|limit| length > limit))
        {
            return Err("prepared Control lease changed generation or exceeded declared payload capacity".into());
        }
        if token.is_empty()
            || token.len() > 128
            || capacity < self.metrics.limits.min_region_bytes
            || capacity > self.metrics.limits.max_region_bytes
            || length > capacity - PAYLOAD_OFFSET
        {
            self.metrics.update(|counts| counts.protocol_errors += 1);
            return Err(Box::new(RecordedFailure(
                "invalid Control SHM descriptor shape".into(),
            )));
        }
        if self.incoming_token != token {
            let descriptor = descriptor.ok_or("new Control SHM token requires a descriptor")?;
            self.incoming = None;
            self.metrics.reserve(capacity, false)?;
            let memory = match SharedRegion::map_readonly(descriptor, capacity) {
                Ok(memory) => memory,
                Err(error) => {
                    // No mapping was opened, so don't increment mapping_closes.
                    self.metrics
                        .update(|counts| counts.mapped_bytes -= capacity);
                    return Err(error.into());
                }
            };
            self.incoming = Some(Region {
                memory,
                metrics: Arc::clone(&self.metrics),
                owned: false,
            });
            self.incoming_token = token.to_owned();
            self.metrics.update(|counts| counts.mapping_opens += 1);
        } else {
            if descriptor.is_some()
                || self
                    .incoming
                    .as_ref()
                    .map(|region| region.memory.size())
                    != Some(capacity)
            {
                return Err("reused Control SHM token changed shape or repeated descriptor".into());
            }
            self.metrics.update(|counts| counts.mapping_reuses += 1);
        }
        let payload = self
            .incoming
            .as_ref()
            .expect("validated incoming region")
            .memory
            .read_payload(length)?;
        self.metrics.update(|counts| {
            counts.payload_reads += 1;
            counts.payload_bytes_read += payload.len();
        });
        Ok(payload)
    }
}
impl Drop for ConnectionMemory {
    fn drop(&mut self) {
        self.outgoing = None;
        self.incoming = None;
        self.metrics.update(|counts| {
            counts.active_channels -= 1;
            counts.channels_closed += 1;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_rejects_v4_and_mixed_version_labels() {
        for (policy, protocol) in [
            ("forwarded_shm_v4", "binary_shm_v4"),
            ("forwarded_shm_v4", "binary_shm_v5"),
            ("forwarded_shm_v5", "binary_shm_v4"),
        ] {
            let error = Limits::negotiate(&serde_json::json!({
                "control_local_payload_policy": policy,
                "control_local_protocol": protocol,
            })).unwrap_err();
            assert!(error.to_string().contains("upgrade runtime and SDK together"));
        }
    }

    fn metrics() -> Arc<Metrics> {
        Metrics::new(Limits {
            min_region_bytes: 4096,
            max_region_bytes: 2 * 1024 * 1024,
            max_channels: 4,
            max_owned_bytes: 4 * 1024 * 1024,
            max_mapped_bytes: 4 * 1024 * 1024,
        })
    }

    #[test]
    fn empty_small_bulk_growth_reuse_and_teardown() {
        let metrics = metrics();
        {
            let mut sender = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
            let mut receiver = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
            for size in [0, 64, 1024, 4096, 65536, 1024 * 1024, 64] {
                let payload = vec![size as u8; size];
                let changed = sender.write(&payload).unwrap();
                let descriptor = changed.then(|| sender.descriptor().try_clone_to_owned().unwrap());
                let actual = receiver
                    .read(
                        sender.token(),
                        sender.capacity(),
                        size,
                        descriptor,
                    )
                    .unwrap();
                assert_eq!(actual, payload);
            }
            assert!(sender.capacity() < 2 * 1024 * 1024);
            assert!(metrics.snapshot()["region_reuses"].as_u64().unwrap() >= 3);
            assert_eq!(
                metrics.snapshot()["mapping_opens"],
                metrics.snapshot()["regions_created"]
            );
        }
        let counts = metrics.snapshot();
        assert_eq!(counts["active_channels"], 0);
        assert_eq!(counts["owned_bytes"], 0);
        assert_eq!(counts["mapped_bytes"], 0);
        assert_eq!(counts["mapping_opens"], counts["mapping_closes"]);
    }

    #[test]
    fn capacity_missing_descriptor_and_channel_limits_are_explicit() {
        let metrics = metrics();
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        assert!(memory.write(&vec![0; 2 * 1024 * 1024]).is_err());
        assert!(memory.read("unknown", 4096, 1, None).is_err());
        let channels: Vec<_> = (0..3)
            .map(|_| ConnectionMemory::new(Arc::clone(&metrics)).unwrap())
            .collect();
        assert!(ConnectionMemory::new(Arc::clone(&metrics)).is_err());
        drop(channels);
        assert!(ConnectionMemory::new(Arc::clone(&metrics)).is_ok());
    }

    #[test]
    fn resize_budget_includes_old_and_new_and_rolls_back() {
        let metrics = Metrics::new(Limits {
            min_region_bytes: 4096,
            max_region_bytes: 16384,
            max_channels: 2,
            max_owned_bytes: 16384,
            max_mapped_bytes: 16384,
        });
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        memory.write(&[1; 4096]).unwrap(); // 8192-byte region
        let previous = memory.token().to_owned();
        assert!(memory.write(&[2; 8192]).is_err()); // 8192 + 16384 > budget
        assert_eq!(memory.token(), previous);
        assert_eq!(metrics.snapshot()["owned_bytes"], 8192);
        memory.write(&[3; 1]).unwrap();
        drop(memory);
        assert_eq!(metrics.snapshot()["owned_bytes"], 0);
    }

    #[test]
    fn capacity_error_is_not_double_counted_as_io() {
        let metrics = metrics();
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        let error = memory.write(&vec![0; 2 * 1024 * 1024]).unwrap_err();
        metrics.record_error(error.as_ref());
        assert_eq!(metrics.snapshot()["capacity_errors"], 1);
        assert_eq!(metrics.snapshot()["io_errors"], 0);
        assert_eq!(metrics.snapshot()["protocol_errors"], 0);
        metrics.record_error(&std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad frame",
        ));
        assert_eq!(metrics.snapshot()["protocol_errors"], 1);
        metrics.record_error(&std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timeout",
        ));
        assert_eq!(metrics.snapshot()["io_errors"], 1);
    }
}
