use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU16, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(test)]
use serde_json::json;
use serde_json::Value as JsonValue;

use crate::control::{ControlClient, ControlRoute};
use crate::logger::Logger;
use crate::sync::join_within;
use crate::worker::Workers;
use crate::ClientResult;

/// Local Control v5 (`forwarded_shm_v5` / `binary_shm_v5`): framing, SHM
/// leases, preparation, result-ready completion and the provider server.
#[path = "control_shm_transport.rs"]
pub(crate) mod production;

#[derive(Debug, Clone)]
pub struct ControlRequest {
    pub sender: String,
    /// The connection was proven to belong to R2Kernel Control.
    pub manager_verified: bool,
    pub topic: String,
    pub payload: Vec<u8>,
    pub timestamp_ns: i64,
    pub period_ms: f32,
    pub deadline_ms: f32,
}

#[derive(Debug, Clone)]
pub struct ControlResponse {
    pub timestamp_ns: i64,
    pub status: u16,
    pub payload: Vec<u8>,
}

pub struct ManagedControlClient {
    orch: ControlClient,
    source_subsystem_name: String,
    routes: BTreeMap<String, ControlRoute>,
    production_channels: BTreeMap<String, BTreeMap<String, production::Channel>>,
}

pub struct ManagedControlServer {
    registration: HandlerRegistration,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    endpoint: PathBuf,
}

/// The Control registration of a running handler server. After Control lost
/// the subsystem's registration it is repeated unchanged (same endpoint, bind
/// host and requested port); the server and its handlers keep running.
#[derive(Clone)]
pub(crate) struct HandlerRegistration {
    subsystem: String,
    endpoint: String,
    bind_host: String,
    requested_port: u16,
    assigned_port: Arc<AtomicU16>,
}

impl HandlerRegistration {
    fn new(subsystem: &str, endpoint: &Path, bind_host: &str, requested_port: u16, assigned_port: u16) -> Self {
        Self {
            subsystem: subsystem.to_string(),
            endpoint: endpoint.to_string_lossy().into_owned(),
            bind_host: bind_host.to_string(),
            requested_port,
            assigned_port: Arc::new(AtomicU16::new(assigned_port)),
        }
    }

    /// One registration request for the running server. Fails when Control
    /// assigns no Control port.
    pub(crate) fn register_again(&self, orch: &ControlClient) -> ClientResult<()> {
        let registration =
            orch.register_control_handler(&self.subsystem, &self.endpoint, &self.bind_host, self.requested_port)?;
        if registration.control_port == 0 {
            return Err("Control did not accept the Control handler registration".into());
        }
        self.assigned_port.store(registration.control_port, Ordering::Release);
        Ok(())
    }
}

impl ManagedControlServer {
    pub(crate) fn handler_registration(&self) -> HandlerRegistration {
        self.registration.clone()
    }
}

impl HandlerRegistration {
    /// The port that Control assigned last.
    pub(crate) fn port(&self) -> u16 {
        self.assigned_port.load(Ordering::Acquire)
    }
}

/// How long the end of a handler server waits for its connections.
const STOP_GRACE: Duration = Duration::from_secs(1);
const LOCAL_MAGIC: &[u8; 4] = b"SRLC";
const LOCAL_VERSION: u8 = 5;
const KIND_TRANSACT_REQ: u8 = 3;
const KIND_TRANSACT_RESP: u8 = 4;
const KIND_RESPONSE_CONSUMED: u8 = 5;
const KIND_RESPONSE_RELEASED: u8 = 6;
const KIND_PREPARE_REQ: u8 = 7;
const KIND_PREPARE_RESP: u8 = 8;
const KIND_HANDLER_REQ: u8 = 11;
const KIND_HANDLER_RESP: u8 = 12;
const KIND_HANDLER_PREPARE_REQ: u8 = 13;
const KIND_HANDLER_PREPARE_RESP: u8 = 14;
const KIND_ERROR: u8 = 255;

impl ManagedControlClient {
    /// A client of a registered subsystem.
    pub fn new(orch: ControlClient, source_subsystem_name: String) -> Self {
        Self {
            orch,
            source_subsystem_name,
            routes: BTreeMap::new(),
            production_channels: BTreeMap::new(),
        }
    }

    /// The address of a target. Lanes to another address are closed.
    pub fn set_route(&mut self, target: &str, route: ControlRoute) {
        if let Some(lanes) = self.production_channels.get_mut(target) {
            lanes.retain(|_, lane| lane.leads_to(&route));
        }
        self.routes.insert(target.to_string(), route);
    }

    /// Whether the lane was prepared and still works.
    pub fn is_prepared(&self, target: &str, topic: &str) -> bool {
        self.production_channels.get(target).and_then(|lanes| lanes.get(topic))
            .is_some_and(|lane| lane.is_prepared())
    }

    /// Opens a lane with room for payloads of these sizes. The provider does
    /// the same; its handler is not called.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_until(
        &mut self, target: &str, topic: &str, request_capacity: usize, response_capacity: usize,
        timeout: Duration, result_ready: bool, deadline: Instant,
    ) -> ClientResult<()> {
        let timeout_ms = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        if timeout_ms <= 0 || request_capacity > u32::MAX as usize || response_capacity > u32::MAX as usize {
            return Err("Control preparation requires positive timeout and representable capacities".into());
        }
        let contract = production::PreparationContract { request_capacity, response_capacity, timeout_ms };
        production::prepare_until(self, target, topic, contract, result_ready, deadline)
    }

    /// One request. With `result_ready` the answer returns before Control
    /// confirmed the release of its buffer; the lane waits for that before the
    /// next request.
    #[allow(clippy::too_many_arguments)]
    pub fn transact_until(
        &mut self, target: &str, topic: &str, payload: &[u8], timestamp_ns: i64, period_ms: f32, deadline_ms: f32,
        priority: Option<i32>, result_ready: bool, deadline: Instant,
    ) -> ClientResult<ControlResponse> {
        production::transact_with_deadline(self, target, topic, payload, timestamp_ns,
            period_ms, deadline_ms, priority, result_ready, deadline)
    }

    /// Waits for a lane's outstanding release without sending a request. A
    /// failed release stays an error until the lane is opened again.
    pub fn wait_reclaimed_until(&mut self, target: &str, topic: &str, deadline: Instant) -> ClientResult<()> {
        match self.production_channels.get_mut(target).and_then(|lanes| lanes.get_mut(topic)) {
            Some(lane) => lane.wait_reclaimed(deadline),
            None => Ok(()),
        }
    }
}

fn encode_managed_source_topic(source: &str, topic: &str) -> ClientResult<String> {
    crate::source_topic::encode_source_topic(source, topic)
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
}

impl ManagedControlServer {
    pub fn start(
        subsystem: &str,
        orch: ControlClient,
        bind_host: &str,
        requested_port: u16,
        log: Arc<Logger>,
        workers: Arc<Workers>,
        handler: Arc<dyn Fn(ControlRequest) -> ControlResponse + Send + Sync + 'static>,
    ) -> ClientResult<Self> {
        production::start_server(subsystem, orch, bind_host, requested_port, log, workers, handler)
    }
}

fn apply_local_ipc_socket_policy(path: &Path) -> std::io::Result<()> {
    let group =
        std::env::var("R2KERNEL_RUNTIME_IPC_GROUP").unwrap_or_else(|_| "r2kernel".to_string());
    if let Some(gid) = lookup_group_id(group.trim())? {
        let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid local IPC socket path",
            )
        })?;
        // SAFETY: a valid C string; the call keeps no pointer.
        let rc = unsafe { libc::chown(c_path.as_ptr(), !0 as libc::uid_t, gid) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(socket_mode()?))
}

/// `R2KERNEL_RUNTIME_IPC_SOCKET_MODE`, or 0660.
fn socket_mode() -> std::io::Result<u32> {
    parse_socket_mode(&std::env::var("R2KERNEL_RUNTIME_IPC_SOCKET_MODE").unwrap_or_default())
}

fn parse_socket_mode(value: &str) -> std::io::Result<u32> {
    let text = value.trim();
    if text.is_empty() {
        return Ok(0o660);
    }
    if text.len() > 4 || !text.bytes().all(|digit| matches!(digit, b'0'..=b'7')) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
            format!("R2KERNEL_RUNTIME_IPC_SOCKET_MODE must be an octal file mode: {text}")));
    }
    Ok(u32::from_str_radix(text, 8).expect("one to four octal digits"))
}

pub(crate) fn lookup_group_id(group: &str) -> std::io::Result<Option<libc::gid_t>> {
    if group.is_empty() {
        return Ok(None);
    }
    let c_group = CString::new(group)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid group name"))?;
    // SAFETY: a C structure of pointers and numbers, for which zero is valid.
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    let mut buffer = vec![0u8; 4096];
    // SAFETY: valid out pointers, and a buffer of the given length that outlives
    // the use of `grp`.
    let rc = unsafe {
        libc::getgrnam_r(
            c_group.as_ptr(),
            &mut grp,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut result,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc));
    }
    if result.is_null() {
        return Ok(None);
    }
    Ok(Some(grp.gr_gid))
}

impl ManagedControlServer {
    /// Ends the server. Returns whether its handlers ended within the limit; one
    /// that did not goes on in its own thread.
    pub(crate) fn stop(mut self) -> bool {
        self.end()
    }

    fn end(&mut self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        let ended = self.thread.take().is_none_or(|thread| join_within(thread, STOP_GRACE));
        let _ = std::fs::remove_file(&self.endpoint);
        ended
    }
}

impl Drop for ManagedControlServer {
    fn drop(&mut self) {
        self.end();
    }
}

fn append_header(buf: &mut Vec<u8>, kind: u8) {
    buf.extend_from_slice(LOCAL_MAGIC);
    buf.push(LOCAL_VERSION);
    buf.push(kind);
}

fn append_u8(buf: &mut Vec<u8>, value: u8) {
    buf.push(value);
}

fn append_u16(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn append_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn append_i64(buf: &mut Vec<u8>, value: i64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn append_f32(buf: &mut Vec<u8>, value: f32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn append_string(buf: &mut Vec<u8>, value: &str) {
    append_u32(buf, value.len() as u32);
    buf.extend_from_slice(value.as_bytes());
}

fn read_u8(payload: &[u8], pos: &mut usize) -> Result<u8, String> {
    if *pos >= payload.len() {
        return Err("unexpected end of local Control frame".to_string());
    }
    let value = payload[*pos];
    *pos += 1;
    Ok(value)
}

fn read_u16(payload: &[u8], pos: &mut usize) -> Result<u16, String> {
    if payload.len().saturating_sub(*pos) < 2 {
        return Err("unexpected end of local Control frame".to_string());
    }
    let value = u16::from_le_bytes([payload[*pos], payload[*pos + 1]]);
    *pos += 2;
    Ok(value)
}

fn read_u32(payload: &[u8], pos: &mut usize) -> Result<u32, String> {
    if payload.len().saturating_sub(*pos) < 4 {
        return Err("unexpected end of local Control frame".to_string());
    }
    let value = u32::from_le_bytes([
        payload[*pos],
        payload[*pos + 1],
        payload[*pos + 2],
        payload[*pos + 3],
    ]);
    *pos += 4;
    Ok(value)
}

fn read_i64(payload: &[u8], pos: &mut usize) -> Result<i64, String> {
    if payload.len().saturating_sub(*pos) < 8 {
        return Err("unexpected end of local Control frame".to_string());
    }
    let value = i64::from_le_bytes([
        payload[*pos],
        payload[*pos + 1],
        payload[*pos + 2],
        payload[*pos + 3],
        payload[*pos + 4],
        payload[*pos + 5],
        payload[*pos + 6],
        payload[*pos + 7],
    ]);
    *pos += 8;
    Ok(value)
}

fn read_f32(payload: &[u8], pos: &mut usize) -> Result<f32, String> {
    if payload.len().saturating_sub(*pos) < 4 {
        return Err("unexpected end of local Control frame".to_string());
    }
    let value = f32::from_le_bytes([
        payload[*pos],
        payload[*pos + 1],
        payload[*pos + 2],
        payload[*pos + 3],
    ]);
    *pos += 4;
    Ok(value)
}

fn read_string(payload: &[u8], pos: &mut usize) -> Result<String, String> {
    let length = read_u32(payload, pos)? as usize;
    if payload.len().saturating_sub(*pos) < length {
        return Err("unexpected end of local Control frame".to_string());
    }
    let text = String::from_utf8(payload[*pos..*pos + length].to_vec())
        .map_err(|_| "invalid utf-8 in local Control frame".to_string())?;
    *pos += length;
    Ok(text)
}

fn read_bytes(payload: &[u8], pos: &mut usize) -> Result<Vec<u8>, String> {
    let length = read_u32(payload, pos)? as usize;
    if payload.len().saturating_sub(*pos) < length {
        return Err("unexpected end of local Control frame".to_string());
    }
    let bytes = payload[*pos..*pos + length].to_vec();
    *pos += length;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_modes_follow_the_shared_cases() {
        let cases = crate::yaml::shared_cases("ipc-socket-mode.yaml");
        assert_eq!(cases.len(), 10);
        for case in cases {
            let mode = parse_socket_mode(case["env"].as_str().unwrap_or(""));
            match case["error"].as_str() {
                Some(error) => assert!(mode.unwrap_err().to_string().contains(error), "{case}"),
                None => assert_eq!(format!("{:04o}", mode.unwrap()), case["mode"].as_str().unwrap(), "{case}"),
            }
        }
    }

    #[test]
    fn managed_transact_topic_declares_configured_subsystem_identity() {
        assert_eq!(
            encode_managed_source_topic("component.owner", "servo_joint").unwrap(),
            "__r2kernel_source_v1__:636f6d706f6e656e742e6f776e6572:servo_joint"
        );
        assert!(encode_managed_source_topic("component.owner", "__r2kernel_source_v2__:x").is_err());
    }
}
