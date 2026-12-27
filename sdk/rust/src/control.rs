use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::control_frame::connect_until;
use crate::control_runtime::production::manager_auth;
use crate::start_limits::{NoReply, StartLimits};
use crate::ClientResult;

const DEFAULT_CONTROL_SOCKET: &str = "/run/r2kernel/control.sock";

/// Largest accepted reply. A route names every message type of its target.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// Machine-readable `reason`s of the registration refusals with which Control
/// asks the subsystem to register again: the replacement of an
/// expired registration of the same name is still waiting for other Event
/// resource operations, or its cleanup still runs.
pub const REGISTRATION_RETRY_REASONS: [&str; 2] = ["registration_gate_busy", "registration_cleanup_pending"];

/// Control refused a registration with one of `REGISTRATION_RETRY_REASONS`.
#[derive(Debug, Clone)]
pub struct RegistrationRetryRefusal {
    pub reason: String,
    pub message: String,
}

impl std::fmt::Display for RegistrationRetryRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Control refused the registration ({}): {}", self.reason, self.message)
    }
}

impl std::error::Error for RegistrationRetryRefusal {}

/// Control explicitly marked this registration refusal as non-retryable.
#[derive(Debug, Clone)]
pub struct PermanentRegistrationRefusal {
    pub error_code: Option<String>,
    pub message: String,
}

impl std::fmt::Display for PermanentRegistrationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Control permanently refused the registration")?;
        if let Some(code) = &self.error_code {
            write!(f, " ({code})")?;
        }
        write!(f, ": {}", self.message)
    }
}

impl std::error::Error for PermanentRegistrationRefusal {}

#[derive(Debug, Clone)]
pub struct ControlConfig {
    pub socket_path: PathBuf,
    /// Prove before every request that the socket belongs to R2Kernel Control.
    verify_peer: bool,
    start: StartLimits,
}

#[derive(Debug, Clone)]
pub struct RegistrationInfo {
    pub topic_buffer_pool_name: String,
    pub topic_buffer_pool_slot_size: usize,
    pub topic_buffer_pool_slot_count: usize,
    pub clock: ClockStatus,
    /// Socket of Control for local requests.
    pub local_control_endpoint: String,
    /// Why the clock settings above are not in use.
    pub clock_failure: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ClockStatus {
    pub source: String,
    pub correction_ns: i64,
    pub correction_applied: bool,
    pub rtt_ns: i64,
    pub uncertainty_ns: i64,
    pub stable: bool,
    pub accepted_for_one_way: bool,
}

impl Default for ClockStatus {
    fn default() -> Self {
        Self {
            source: "local_unsynced".to_string(),
            correction_ns: 0,
            correction_applied: false,
            rtt_ns: -1,
            uncertainty_ns: -1,
            stable: false,
            accepted_for_one_way: false,
        }
    }
}

impl ClockStatus {
    fn from_registration_response(response: &JsonValue) -> Self {
        let clock = response
            .get("clock_status")
            .filter(|value| value.is_object())
            .unwrap_or(response);
        let source = json_string(clock, "source")
            .or_else(|| json_string(response, "clock_source"))
            .unwrap_or_else(|| "local_unsynced".to_string());
        let fallback_offset_ns = json_i64(clock, "offset_ns")
            .or_else(|| json_i64(response, "clock_offset_ns"))
            .unwrap_or(0);
        let correction_ns = json_i64(clock, "correction_ns")
            .or_else(|| json_i64(response, "clock_correction_ns"))
            .unwrap_or(fallback_offset_ns);
        let correction_applied = json_bool(clock, "correction_applied")
            .or_else(|| json_bool(response, "clock_correction_applied"))
            .unwrap_or(matches!(
                source.as_str(),
                "r2kernel_logical" | "r2kernel_logical_hw"
            ));
        Self {
            source,
            correction_ns,
            correction_applied,
            rtt_ns: json_i64(clock, "rtt_ns")
                .or_else(|| json_i64(response, "clock_rtt_ns"))
                .unwrap_or(-1),
            uncertainty_ns: json_i64(clock, "uncertainty_ns")
                .or_else(|| json_i64(response, "clock_uncertainty_ns"))
                .unwrap_or(-1),
            stable: json_bool(clock, "stable")
                .or_else(|| json_bool(response, "clock_stable"))
                .unwrap_or(false),
            accepted_for_one_way: json_bool(clock, "accepted_for_one_way")
                .or_else(|| json_bool(response, "clock_accepted_for_one_way"))
                .unwrap_or(false),
        }
    }

    pub fn apply_to_process(&self) -> ClientResult<()> {
        let applied_offset_ns = if self.correction_applied {
            self.correction_ns
        } else {
            0
        };
        crate::library::clock_configure(
            applied_offset_ns, self.rtt_ns, self.uncertainty_ns,
            crate::clock::ClockSource::code_of(&self.source), self.stable, self.accepted_for_one_way,
        ).map_err(|error| format!("clock settings from Control were not applied: {error}").into())
    }
}

#[derive(Debug, Clone)]
pub struct SubscriberInfo {
    pub lock_name: String,
}

#[derive(Debug, Clone)]
pub struct PublisherInfo {
    pub publisher: String,
    pub publish_slot_index: usize,
    pub queue_depth: usize,
    pub entry_slot_count: usize,
    pub lock_name: Option<String>,
}

/// Host name of a target that is reached through the local socket of Control.
const LOCAL_ROUTE: &str = "local_control";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRoute {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct ControlHandlerRegistration {
    pub control_port: u16,
}

#[derive(Debug, Clone)]
pub struct ControlClient {
    config: ControlConfig,
    shared: Arc<ControlShared>,
}

/// State shared by every clone of one client.
#[derive(Debug)]
struct ControlShared {
    local_shm_metrics: Mutex<Option<Arc<crate::control_shm_memory::Metrics>>>,
    /// Socket for local requests, as the last registration named it.
    local_endpoint: Mutex<String>,
    /// Socket of the root broker that proves the connections of Control to this
    /// subsystem, as the last registration named it.
    broker_socket: Mutex<String>,
    identity: SubsystemIdentity,
}

/// The registration identity Control authenticates: one session per client,
/// this process's PID and its managed resource lease (`R2KERNEL_RESOURCE_LEASE_ID`).
/// Every subsystem-owned request carries the session; a registration made
/// again after Control lost it reuses the same identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubsystemIdentity {
    pub session_id: String,
    pub pid: u32,
    pub lease_id: Option<String>,
}

impl SubsystemIdentity {
    pub fn for_process(subsystem: &str) -> Self {
        let pid = std::process::id();
        let session_id = std::env::var("R2KERNEL_SUBSYSTEM_SESSION_ID")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|value| value.as_nanos())
                    .unwrap_or(0);
                format!("{subsystem}-{pid}-{nonce:x}")
            });
        let lease_id = std::env::var("R2KERNEL_RESOURCE_LEASE_ID")
            .ok()
            .filter(|value| !value.is_empty());
        Self { session_id, pid, lease_id }
    }
}

impl ControlConfig {
    pub fn from_env() -> Self {
        let socket_path = std::env::var("R2KERNEL_CONTROL_SOCKET")
            .ok().filter(|path| !path.is_empty()).unwrap_or_else(|| DEFAULT_CONTROL_SOCKET.to_string());
        Self { socket_path: PathBuf::from(socket_path), verify_peer: true, start: StartLimits::from_env() }
    }

    /// A Control served by a test itself, without the root broker.
    #[cfg(test)]
    pub fn unverified(socket_path: PathBuf) -> Self {
        Self { socket_path, verify_peer: false, start: StartLimits::from_env() }
    }
}

impl ControlClient {
    #[cfg(test)]
    pub fn new(config: ControlConfig) -> Self {
        Self::for_subsystem(config, "r2kernel-rust")
    }

    pub fn for_subsystem(config: ControlConfig, subsystem: &str) -> Self {
        Self {
            config,
            shared: Arc::new(ControlShared {
                local_shm_metrics: Mutex::new(None),
                local_endpoint: Mutex::default(),
                broker_socket: Mutex::default(),
                identity: SubsystemIdentity::for_process(subsystem),
            }),
        }
    }

    pub(crate) fn local_endpoint(&self) -> String {
        crate::sync::lock(&self.shared.local_endpoint).clone()
    }

    pub(crate) fn broker_socket(&self) -> String {
        crate::sync::lock(&self.shared.broker_socket).clone()
    }

    /// Takes the root broker that Control uses.
    fn learn_broker(&self, reply: &JsonValue) -> ClientResult<()> {
        if self.config.verify_peer && manager_auth::is_required()? {
            if let Some(socket) = broker_in_reply(reply)? {
                *crate::sync::lock(&self.shared.broker_socket) = socket;
            }
        }
        Ok(())
    }

    /// Status payload with the registration identity Control checks.
    pub fn session_id(&self) -> &str {
        &self.shared.identity.session_id
    }

    pub(crate) fn with_identity(&self, mut status: JsonValue) -> JsonValue {
        if let Some(object) = status.as_object_mut() {
            object.insert("session_id".into(), json!(self.shared.identity.session_id));
            object.insert("pid".into(), json!(self.shared.identity.pid));
            if let Some(lease_id) = &self.shared.identity.lease_id {
                object.insert("lease_id".into(), json!(lease_id));
            }
        }
        status
    }

    pub(crate) fn control_shm_metrics(
        &self,
    ) -> ClientResult<Arc<crate::control_shm_memory::Metrics>> {
        self.shared
            .local_shm_metrics
            .lock()
            .map_err(|_| "Control SHM negotiation lock poisoned")?
            .clone()
            .ok_or_else(|| {
                "Control SHM limits were not negotiated; register the subsystem first".into()
            })
    }

    pub fn control_socket_path(&self) -> &Path {
        &self.config.socket_path
    }

    pub fn register_subsystem(
        &self,
        subsystem: &str,
        notify_endpoint: Option<&str>,
    ) -> ClientResult<RegistrationInfo> {
        let mut payload = self.with_identity(json!({
            "cmd": "register_subsystem",
            "subsystem": subsystem,
        }));
        if let Some(endpoint) = notify_endpoint.filter(|value| !value.trim().is_empty()) {
            payload["notify_endpoint"] = json!(endpoint);
        }
        let response = self.exchange_at_start(&payload)?;
        registration_refusal(&response)?;
        self.learn_broker(&response)?;
        let limits = crate::control_shm_memory::Limits::negotiate(&response)?;
        {
            let mut metrics = self
                .shared
                .local_shm_metrics
                .lock()
                .map_err(|_| "Control SHM negotiation lock poisoned")?;
            if let Some(existing) = metrics.as_ref() {
                if existing.limits != limits {
                    return Err(
                        "Control SHM limits changed; recreate the client before reconnecting"
                            .into(),
                    );
                }
            } else {
                *metrics = Some(crate::control_shm_memory::Metrics::new(limits));
            }
        }
        let mut info = RegistrationInfo::from_reply(&response);
        crate::sync::lock(&self.shared.local_endpoint).clone_from(&info.local_control_endpoint);
        info.clock_failure = info.clock.apply_to_process().err().map(|error| error.to_string());
        Ok(info)
    }

    pub fn refresh_clock_status(&self) -> ClientResult<ClockStatus> {
        let response = self.exchange_json(
            &json!({
                "cmd": "clock_status",
            }),
            0.2,
        )?;
        if response.get("res").and_then(JsonValue::as_str) != Some("ok") {
            return Err(format!("failed to refresh clock status: {response}").into());
        }
        let clock = ClockStatus::from_registration_response(&response);
        clock.apply_to_process()?;
        Ok(clock)
    }

    /// Confirm cold metadata reaches the backend before registering resources.
    pub fn update_subsystem_status_confirmed(&self, status: JsonValue) -> ClientResult<()> {
        let response = self.exchange_json(
            &json!({"cmd":"update_subsystem_status","param":self.with_identity(status)}),
            1.0,
        )?;
        status_acknowledgement(&response)
    }

    pub fn request_publish_slots(
        &self,
        subsystem: &str,
        topic: &str,
        size: usize,
        mode: &str,
        queue_depth: usize,
    ) -> ClientResult<(usize, usize, usize, Vec<SubscriberInfo>, i64)> {
        let response = self.exchange_at_start(
            &json!({
                "cmd": "request_publish_slots",
                "session_id": self.shared.identity.session_id,
                "subsystem": subsystem,
                "topic": topic,
                "size": size,
                "mode": mode,
                "queue_depth": queue_depth.max(1),
            }),
        )?;
        control_reply_refusal(&response, "publish slot request")?;
        let slot_index = response
            .get("publish_slot_index")
            .and_then(JsonValue::as_u64)
            .ok_or("missing publish_slot_index")? as usize;
        let queue_depth = response
            .get("queue_depth")
            .and_then(JsonValue::as_u64)
            .unwrap_or(queue_depth.max(1) as u64) as usize;
        let entry_slot_count = response
            .get("entry_slot_count")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1) as usize;
        let subscribers = response
            .get("subscribers")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|item| Some(SubscriberInfo { lock_name: item.get("lock_name")?.as_str()?.to_string() }))
            .collect::<Vec<_>>();
        let barrier_ms = response
            .get("event_startup_barrier_ms")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0);
        Ok((
            slot_index,
            queue_depth.max(1),
            entry_slot_count.max(1),
            subscribers,
            barrier_ms,
        ))
    }

    pub fn register_subscription(
        &self,
        subsystem: &str,
        topic: &str,
        size: usize,
        mode: &str,
    ) -> ClientResult<(Vec<PublisherInfo>, i64)> {
        let response = self.exchange_at_start(
            &json!({
                "cmd": "register_subscription",
                "session_id": self.shared.identity.session_id,
                "subsystem": subsystem,
                "topic": topic,
                "size": size,
                "mode": mode,
            }),
        )?;
        control_reply_refusal(&response, "subscription")?;
        let publishers = response
            .get("publishers")
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                Some(PublisherInfo {
                    publisher: item.get("publisher")?.as_str()?.to_string(),
                    publish_slot_index: item.get("publish_slot_index")?.as_u64()? as usize,
                    queue_depth: item
                        .get("queue_depth")
                        .and_then(JsonValue::as_u64)
                        .unwrap_or(1) as usize,
                    entry_slot_count: item
                        .get("entry_slot_count")
                        .and_then(JsonValue::as_u64)
                        .unwrap_or(1) as usize,
                    lock_name: item
                        .get("lock_name")
                        .and_then(JsonValue::as_str)
                        .map(ToString::to_string),
                })
            })
            .collect::<Vec<_>>();
        let barrier_ms = response
            .get("event_startup_barrier_ms")
            .and_then(JsonValue::as_i64)
            .unwrap_or(0);
        Ok((publishers, barrier_ms))
    }

    /// Whether Control can forward requests to `subsystem`.
    pub fn has_control_route(&self, subsystem: &str) -> ClientResult<bool> {
        let route = self.exchange_json(&json!({"cmd": "resolve_control_target", "subsystem": subsystem}), 1.0)?;
        Ok(route["res"] == "ok" && ControlRoute::from_reply(&route).is_some())
    }

    pub fn register_control_handler(
        &self,
        subsystem: &str,
        endpoint: &str,
        bind_host: &str,
        port: u16,
    ) -> ClientResult<ControlHandlerRegistration> {
        let response = self.exchange_at_start(
            &json!({
                "cmd": "register_control_handler",
                "session_id": self.shared.identity.session_id,
                "subsystem": subsystem,
                "endpoint": endpoint,
                "local_protocol": "binary_shm_v5",
                "bind_host": bind_host,
                "port": port,
            }),
        )?;
        control_reply_refusal(&response, "Control handler registration")?;
        self.learn_broker(&response)?;
        Ok(ControlHandlerRegistration::from_reply(&response))
    }

    /// Tells Control that this subsystem ended. Best effort: Control also
    /// notices a missing heartbeat.
    pub fn inform_down(&self, subsystem: &str, notify_endpoint: &str) {
        let report = self.with_identity(json!({
            "cmd": "inform_subsystem_down", "subsystem": subsystem, "notify_endpoint": notify_endpoint,
        }));
        let _ = self.notify(&report, Duration::from_millis(200));
    }

    /// A request that belongs to the start; see [`StartLimits`].
    fn exchange_at_start(&self, payload: &JsonValue) -> ClientResult<JsonValue> {
        self.exchange_until(payload, Instant::now() + self.config.start.request_timeout)
            .map_err(|error| NoReply(error).into())
    }

    /// Repeats a request of the start while Control does not answer.
    pub fn at_start<T>(&self, attempt: impl FnMut() -> ClientResult<T>, log: impl Fn(&str)) -> ClientResult<T> {
        self.config.start.retry(attempt, log)
    }

    pub fn exchange_json(&self, payload: &JsonValue, timeout_s: f64) -> ClientResult<JsonValue> {
        self.exchange_until(payload, Instant::now() + Duration::from_secs_f64(timeout_s))
    }

    /// One request and its reply before `deadline`. Control refuses new
    /// connections for a moment when many subsystems start together; the
    /// request is then repeated, since Control did not read it.
    pub fn exchange_until(&self, payload: &JsonValue, deadline: Instant) -> ClientResult<JsonValue> {
        let request = serde_json::to_vec(payload)?;
        loop {
            let reply: JsonValue = serde_json::from_slice(&self.send(&request, deadline)?)?;
            let pause = Duration::from_millis(10 + u64::from(jitter() % 41));
            if !is_admission_refusal(&reply) || Instant::now() + pause >= deadline {
                return Ok(reply);
            }
            std::thread::sleep(pause);
        }
    }

    /// A request whose reply does not matter. It returns when Control has
    /// closed the connection.
    pub fn notify(&self, payload: &JsonValue, timeout: Duration) -> ClientResult<()> {
        self.send(&serde_json::to_vec(payload)?, Instant::now() + timeout).map(|_| ())
    }

    /// A request that nobody waits for. A refusal of Control stays unknown.
    pub fn post(&self, payload: &JsonValue, timeout: Duration) -> ClientResult<()> {
        let (deadline, running) = (Instant::now() + timeout, AtomicBool::new(false));
        let mut stream = self.connect(deadline, &running)?;
        match manager_auth::send_until(&mut stream, &serde_json::to_vec(payload)?, deadline, &running)? {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

    fn send(&self, request: &[u8], deadline: Instant) -> ClientResult<Vec<u8>> {
        let running = AtomicBool::new(false);
        let mut stream = self.connect(deadline, &running)?;
        manager_auth::exchange_until(&mut stream, request, deadline, MAX_REPLY_BYTES, &running)
    }

    fn connect(&self, deadline: Instant, running: &AtomicBool) -> ClientResult<UnixStream> {
        let path = self.config.socket_path.to_str().ok_or("Control socket path is not UTF-8")?;
        let stream = connect_until(path, deadline, running).map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
            match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => self.unavailable(),
                _ => error.into(),
            }
        })?;
        if self.config.verify_peer {
            manager_auth::verify(&stream, deadline, running)?;
        }
        Ok(stream)
    }

    fn unavailable(&self) -> Box<dyn std::error::Error + Send + Sync> {
        format!(
            "R2Kernel control socket is not available at {}; start r2kernel-control or set R2KERNEL_CONTROL_SOCKET",
            self.config.socket_path.display()
        ).into()
    }
}

/// Different enough between processes that wait for the same Control.
fn jitter() -> u32 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |now| now.subsec_micros())
}

/// Control's Unix listener refused the connection before it read the request
/// (sdk/testdata/wire/admission-refusal-reply.json).
fn is_admission_refusal(reply: &JsonValue) -> bool {
    reply.get("status").and_then(JsonValue::as_str) == Some("error")
        && json_bool(reply, "retryable") == Some(true)
        && reply.get("reason").is_none()
}

fn json_string(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn json_i64(value: &JsonValue, key: &str) -> Option<i64> {
    value.get(key).and_then(JsonValue::as_i64)
}

fn json_bool(value: &JsonValue, key: &str) -> Option<bool> {
    value.get(key).and_then(JsonValue::as_bool)
}

/// A refused Control request: `{status: "error", error}` (no `res`), or a
/// reply whose `res` is not "ok" (sdk/testdata/wire/error-reply.json).
pub(crate) fn control_reply_refusal(response: &JsonValue, what: &str) -> ClientResult<()> {
    let refused = response.get("status").and_then(JsonValue::as_str) == Some("error")
        || response.get("res").and_then(JsonValue::as_str).is_some_and(|res| res != "ok");
    if !refused {
        return Ok(());
    }
    let message = response.get("error").and_then(JsonValue::as_str).map(str::to_string)
        .unwrap_or_else(|| response.to_string());
    Err(format!("Control refused the {what}: {message}").into())
}

/// An explicit `retryable: false` takes precedence over legacy retry reasons
/// (sdk/testdata/wire/registration-refusal-reply.json).
fn registration_refusal(response: &JsonValue) -> ClientResult<()> {
    let Err(error) = control_reply_refusal(response, "registration") else { return Ok(()) };
    let message = || json_string(response, "error").unwrap_or_else(|| response.to_string());
    if response.get("status").and_then(JsonValue::as_str) == Some("error")
        && json_bool(response, "retryable") == Some(false)
    {
        return Err(Box::new(PermanentRegistrationRefusal {
            error_code: json_string(response, "error_code"),
            message: message(),
        }));
    }
    let retry = response.get("reason").and_then(JsonValue::as_str)
        .filter(|reason| REGISTRATION_RETRY_REASONS.contains(reason));
    if let Some(reason) = retry {
        return Err(Box::new(RegistrationRetryRefusal { reason: reason.to_string(), message: message() }));
    }
    Err(error)
}

/// The socket of the root broker, for a program that requires its proof. A
/// Control without a broker cannot serve it; an old one does not tell.
fn broker_in_reply(reply: &JsonValue) -> ClientResult<Option<String>> {
    match json_bool(reply, "manager_peer_auth_required") {
        None => Ok(None),
        Some(false) => Err("Production SDK cannot accept disabled manager authentication".into()),
        Some(true) => json_string(reply, "resource_service_socket").filter(|path| !path.is_empty()).map(Some)
            .ok_or_else(|| "Managed handler root broker socket is unavailable".into()),
    }
}

/// Control's status acknowledgement (sdk/testdata/wire/update-subsystem-status-reply.json).
fn status_acknowledgement(response: &JsonValue) -> ClientResult<()> {
    if response.get("ok").and_then(JsonValue::as_bool) != Some(true)
        || response.get("res").and_then(JsonValue::as_str) != Some("ok")
    {
        return Err(format!("subsystem status was rejected: {response}").into());
    }
    Ok(())
}

impl RegistrationInfo {
    /// The register_subsystem reply (sdk/testdata/wire/register-subsystem-reply.json).
    fn from_reply(response: &JsonValue) -> Self {
        let text = |key: &str| response.get(key).and_then(JsonValue::as_str).unwrap_or("").to_string();
        let count = |key: &str| response.get(key).and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        Self {
            topic_buffer_pool_name: text("topic_buffer_pool_name"),
            topic_buffer_pool_slot_size: count("topic_buffer_pool_slot_size"),
            topic_buffer_pool_slot_count: count("topic_buffer_pool_slot_count"),
            clock: ClockStatus::from_registration_response(response),
            local_control_endpoint: text("control_local_endpoint"),
            clock_failure: None,
        }
    }
}

impl ControlRoute {
    /// The address in a resolve_control_target reply
    /// (sdk/testdata/wire/resolve-control-target-reply.json). A target without
    /// a port is reached through the local socket of Control.
    pub(crate) fn from_reply(route: &JsonValue) -> Option<Self> {
        let host = route["host"].as_str().unwrap_or("");
        let port = route["control_port"].as_u64().and_then(|port| u16::try_from(port).ok()).unwrap_or(0);
        let is_local = route["route_kind"] == LOCAL_ROUTE || host == LOCAL_ROUTE;
        match (is_local, port) {
            _ if host.is_empty() => None,
            (true, 0) => Some(Self { host: LOCAL_ROUTE.into(), port: 0 }),
            (_, 0) => None,
            _ if host == LOCAL_ROUTE => None,
            _ => Some(Self { host: host.into(), port }),
        }
    }
}

impl ControlHandlerRegistration {
    /// The register_control_handler reply (sdk/testdata/wire/register-control-handler-reply.json).
    fn from_reply(response: &JsonValue) -> Self {
        Self { control_port: response.get("control_port").and_then(JsonValue::as_u64).unwrap_or(0) as u16 }
    }
}

#[cfg(test)]
#[path = "control_wire_fixture_tests.rs"]
mod wire_fixture_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_socket_path(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "r2kernel-rust-{label}-{}-{nonce}.sock",
            std::process::id()
        ))
    }

    #[test]
    fn one_way_status_notification_accepts_replyless_server() {
        let socket_path = unique_socket_path("one-way-status");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            let value: JsonValue = serde_json::from_slice(&request).unwrap();
            assert_eq!(value["cmd"], "update_subsystem_status");
            assert_eq!(value["param"]["lifecycle"], "Operating");
            // The backend notification intentionally closes without a JSON reply.
        });
        let client = ControlClient::new(ControlConfig::unverified(socket_path.clone()));
        client
            .notify(&json!({
                "cmd": "update_subsystem_status",
                "param": {"lifecycle": "Operating"},
            }), Duration::from_secs(1))
            .unwrap();
        server.join().unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    #[test]
    fn cold_status_waits_for_backend_acceptance() {
        let socket_path = unique_socket_path("confirmed-status");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            let value: JsonValue = serde_json::from_slice(&request).unwrap();
            assert_eq!(value["cmd"], "update_subsystem_status");
            std::io::Write::write_all(&mut stream, b"{\"ok\":true,\"res\":\"ok\"}").unwrap();
        });
        let client = ControlClient::new(ControlConfig::unverified(socket_path.clone()));
        client
            .update_subsystem_status_confirmed(json!({"lifecycle":"Booting"}))
            .unwrap();
        server.join().unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    #[test]
    fn confirmed_status_rejects_ambiguous_acknowledgements() {
        for response in [
            r#"{"res":"ok"}"#,
            r#"{"ok":false,"res":"ok"}"#,
            r#"{"ok":true,"res":"error"}"#,
        ] {
            let socket_path = unique_socket_path("ambiguous-status");
            let listener = UnixListener::bind(&socket_path).unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                stream.read_to_end(&mut request).unwrap();
                std::io::Write::write_all(&mut stream, response.as_bytes()).unwrap();
            });
            let client = ControlClient::new(ControlConfig::unverified(socket_path.clone()));
            assert!(client.update_subsystem_status_confirmed(json!({})).is_err());
            server.join().unwrap();
            std::fs::remove_file(socket_path).unwrap();
        }
    }

    #[test]
    fn registration_waits_for_a_reply_slower_than_one_second() {
        // Control's lease proof may use 750 ms of a registration; a reply that
        // arrives after 1.3 s must still be accepted within the 2 s bound.
        let socket_path = unique_socket_path("slow-registration");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            let value: JsonValue = serde_json::from_slice(&request).unwrap();
            assert_eq!(value["cmd"], "register_subsystem");
            thread::sleep(Duration::from_millis(1300));
            let response = json!({
                "res": "ok",
                "control_local_endpoint": "/nonexistent/lane.sock",
                "control_local_payload_policy": "forwarded_shm_v5",
                "control_local_protocol": "binary_shm_v5",
                "control_shm_min_region_bytes": 4096,
                "control_shared_buffer_slot_size": 2 * 1024 * 1024,
                "control_shm_max_channels": 8,
                "control_shm_max_owned_bytes": 16 * 1024 * 1024,
                "control_shm_max_mapped_bytes": 16 * 1024 * 1024,
            });
            std::io::Write::write_all(&mut stream, &serde_json::to_vec(&response).unwrap()).unwrap();
        });
        let client = ControlClient::new(ControlConfig::unverified(socket_path.clone()));
        let registration = client.register_subsystem("component.slow", None).unwrap();
        assert_eq!(registration.local_control_endpoint, "/nonexistent/lane.sock");
        server.join().unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    #[test]
    fn control_names_the_broker_that_proves_its_connections() {
        let broker = |reply: JsonValue| broker_in_reply(&reply).map_err(|error| error.to_string());
        assert_eq!(broker(json!({})), Ok(None));
        assert_eq!(broker(json!({"manager_peer_auth_required": true, "resource_service_socket": "/run/other.sock"})), Ok(Some("/run/other.sock".into())));
        assert!(broker(json!({"manager_peer_auth_required": true, "resource_service_socket": ""})).unwrap_err().contains("socket is unavailable"));
        assert!(broker(json!({"manager_peer_auth_required": false})).unwrap_err().contains("disabled manager authentication"));
    }

    #[test]
    fn one_way_status_notification_propagates_socket_open_failure() {
        let client = ControlClient::new(ControlConfig::unverified(unique_socket_path("missing-status")));
        assert!(client
            .notify(&json!({"cmd": "update_subsystem_status", "param": {}}), Duration::from_secs(1))
            .is_err());
    }
}
