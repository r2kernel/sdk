//! Local Control v5 adapter: all application bytes use SHM.
use super::*;
use crate::control_shm_memory::{ConnectionMemory, Metrics};
use crate::control_frame::{
    connect_until, read_frame, read_frame_into, write_frame, Frame, FrameBuffer, FrameView, MAX_FRAME_BYTES,
};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

#[path = "control_shm_reclaimer.rs"]
mod completion;
pub(super) use completion::Channel;
#[path = "control_manager_auth.rs"]
pub(crate) mod manager_auth;
#[path = "control_shm_lane_recovery.rs"]
mod recovery;
pub(super) use completion::PreparationContract;

const LOG_ID: &str = "Control";
/// How long a new connection may stay silent. Control connects only to send a
/// request at once; whoever else can open the socket must not hold on to it.
const FIRST_REQUEST_GRACE: Duration = Duration::from_secs(2);
/// Pause after the listener failed, mostly because of missing descriptors.
const LISTENER_PAUSE: Duration = Duration::from_millis(100);
/// For the answer of a handler, which its caller gets also during a stop.
static NEVER_STOPPED: AtomicBool = AtomicBool::new(false);

/// Control closed the lane cleanly before the next expected frame.
#[derive(Debug)]
struct PeerClosed(&'static str);

/// The exchange deadline expired before any request byte reached Control.
#[derive(Debug)]
struct UnpublishedDeadline(&'static str);

impl std::fmt::Display for PeerClosed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}
impl std::error::Error for PeerClosed {}
impl std::fmt::Display for UnpublishedDeadline {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}
impl std::error::Error for UnpublishedDeadline {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Lease {
    token: String,
    index: u32,
    capacity: usize,
    count: u32,
    length: usize,
}

struct LeaseView<'a> {
    token: &'a str,
    index: u32,
    capacity: usize,
    count: u32,
    length: usize,
}

fn read_string_view<'a>(frame: &'a [u8], position: &mut usize) -> ClientResult<&'a str> {
    let length = read_u32(frame, position)? as usize;
    let end = position.checked_add(length).ok_or("Control string length overflow")?;
    let bytes = frame.get(*position..end).ok_or("truncated Control string")?;
    *position = end;
    Ok(std::str::from_utf8(bytes)?)
}

fn read_lease_view<'a>(frame: &'a [u8], position: &mut usize) -> ClientResult<LeaseView<'a>> {
    if read_u8(frame, position)? != 1 {
        return Err("Control v5 inline application payload is forbidden".into());
    }
    let lease = LeaseView {
        token: read_string_view(frame, position)?,
        index: read_u32(frame, position)?,
        capacity: read_u32(frame, position)? as usize,
        count: read_u32(frame, position)?,
        length: read_u32(frame, position)? as usize,
    };
    if lease.token.is_empty() || lease.index != 0 || lease.count != 1 {
        return Err("invalid Control v5 lease shape".into());
    }
    Ok(lease)
}

fn append_lease_view(output: &mut Vec<u8>, lease: &LeaseView<'_>) {
    append_u8(output, 1);
    append_string(output, lease.token);
    append_u32(output, lease.index);
    append_u32(output, lease.capacity as u32);
    append_u32(output, lease.count);
    append_u32(output, lease.length as u32);
}

fn read_remaining_deadline(frame: &[u8], position: &mut usize, started: Instant) -> ClientResult<Instant> {
    let remaining_ns = read_ticket(frame, position)?;
    if remaining_ns == 0 {
        return Err("Control provider remaining deadline must be positive".into());
    }
    started.checked_add(Duration::from_nanos(remaining_ns))
        .ok_or_else(|| "Control provider remaining deadline overflows".into())
}

fn require_header(frame: &[u8], kind: u8) -> ClientResult<()> {
    if frame.len() >= 6 && &frame[..4] == LOCAL_MAGIC && frame[4] == LOCAL_VERSION && frame[5] == KIND_ERROR {
        let mut position = 6;
        let error = read_string(frame, &mut position)?;
        if position != frame.len() {
            return Err("malformed Control v5 error frame".into());
        }
        return Err(format!("Control v5 runtime error: {error}").into());
    }
    if frame.len() < 6 || &frame[..4] != LOCAL_MAGIC || frame[4] != LOCAL_VERSION || frame[5] != kind {
        return Err(
            "incompatible Control v5 frame; runtime and SDK must be upgraded together".into(),
        );
    }
    Ok(())
}

fn append_lease(output: &mut Vec<u8>, memory: &ConnectionMemory, length: usize) {
    append_u8(output, 1);
    append_string(output, memory.token());
    append_u32(output, 0);
    append_u32(output, memory.capacity() as u32);
    append_u32(output, 1);
    append_u32(output, length as u32);
}

#[cfg(test)]
fn append_lease_fields(output: &mut Vec<u8>, lease: &Lease) {
    append_u8(output, 1);
    append_string(output, &lease.token);
    append_u32(output, lease.index);
    append_u32(output, lease.capacity as u32);
    append_u32(output, lease.count);
    append_u32(output, lease.length as u32);
}

fn append_ticket(output: &mut Vec<u8>, ticket: u64) {
    output.extend_from_slice(&ticket.to_le_bytes());
}

fn read_ticket(frame: &[u8], position: &mut usize) -> ClientResult<u64> {
    if frame.len().saturating_sub(*position) < 8 {
        return Err("truncated Control v5 response ticket".into());
    }
    let ticket = u64::from_le_bytes(frame[*position..*position + 8].try_into()?);
    *position += 8;
    Ok(ticket)
}

fn read_lease_fields(frame: &[u8], position: &mut usize) -> ClientResult<Lease> {
    let lease = read_lease_view(frame, position)?;
    Ok(Lease { token: lease.token.to_owned(), index: lease.index,
        capacity: lease.capacity, count: lease.count, length: lease.length })
}

fn read_lease(
    frame: &[u8],
    position: &mut usize,
    descriptor: Option<OwnedFd>,
    memory: &mut ConnectionMemory,
) -> ClientResult<Vec<u8>> {
    let lease = read_lease_view(frame, position)?;
    if *position != frame.len() {
        return Err("Control v5 lease has trailing data".into());
    }
    memory.read(lease.token, lease.capacity, lease.length, descriptor)
}

#[cfg(test)]
fn send(
    stream: &mut UnixStream,
    payload: &[u8],
    descriptor: Option<BorrowedFd<'_>>,
    metrics: &Metrics,
) -> ClientResult<()> {
    write_frame(stream, payload, descriptor, Instant::now() + Duration::from_secs(5), &AtomicBool::new(false))?;
    if descriptor.is_some() {
        metrics.update(|counts| counts.fd_sent += 1);
    }
    Ok(())
}
#[cfg(test)]
fn receive(stream: &mut UnixStream, metrics: &Metrics) -> ClientResult<Option<Frame>> {
    let frame = read_frame(stream, Instant::now() + Duration::from_secs(5), &AtomicBool::new(false))?;
    if frame
        .as_ref()
        .is_some_and(|frame| frame.descriptor.is_some())
    {
        metrics.update(|counts| counts.fd_received += 1);
    }
    Ok(frame)
}

fn send_until(
    stream: &mut UnixStream,
    payload: &[u8],
    descriptor: Option<BorrowedFd<'_>>,
    metrics: &Metrics,
    deadline: Instant,
    stop: &AtomicBool,
) -> ClientResult<()> {
    write_frame(stream, payload, descriptor, deadline, stop)?;
    if descriptor.is_some() {
        metrics.update(|counts| counts.fd_sent += 1);
    }
    Ok(())
}

fn receive_until(
    stream: &mut UnixStream,
    metrics: &Metrics,
    deadline: Instant,
    stop: &AtomicBool,
) -> ClientResult<Option<Frame>> {
    let frame = read_frame(stream, deadline, stop)?;
    if frame
        .as_ref()
        .is_some_and(|frame| frame.descriptor.is_some())
    {
        metrics.update(|counts| counts.fd_received += 1);
    }
    Ok(frame)
}

fn receive_into_until<'a>(
    stream: &mut UnixStream, buffer: &'a mut FrameBuffer,
    metrics: &Metrics, deadline: Instant, stop: &AtomicBool,
) -> ClientResult<Option<FrameView<'a>>> {
    let frame = read_frame_into(stream, buffer, deadline, stop)?;
    if frame.as_ref().is_some_and(|frame| frame.descriptor.is_some()) {
        metrics.update(|counts| counts.fd_received += 1);
    }
    Ok(frame)
}

#[allow(clippy::too_many_arguments)]
fn consume_response(
    stream: &mut UnixStream,
    metrics: &Metrics,
    response_ticket: u64,
    expected_ticket: u64,
    lease: &LeaseView<'_>,
    deadline: Instant,
    stop: &AtomicBool,
    acknowledgement: &mut Vec<u8>,
) -> ClientResult<()> {
    if response_ticket == 0 || response_ticket != expected_ticket {
        return Err("Control v5 response ticket does not match the next expected ticket".into());
    }
    if response_ticket == u64::MAX {
        return Err("Control v5 response ticket sequence is exhausted".into());
    }
    acknowledgement.clear();
    append_header(acknowledgement, KIND_RESPONSE_CONSUMED);
    append_ticket(acknowledgement, response_ticket);
    append_lease_view(acknowledgement, lease);
    send_until(stream, acknowledgement, None, metrics, deadline, stop)?;

    Ok(())
}

#[cfg(test)]
fn acknowledge_response(
    stream: &mut UnixStream, metrics: &Metrics, response_ticket: u64,
    expected_ticket: u64, lease: &Lease, deadline: Instant, stop: &AtomicBool,
) -> ClientResult<()> {
    let lease = LeaseView { token: &lease.token, index: lease.index, capacity: lease.capacity,
        count: lease.count, length: lease.length };
    consume_response(stream, metrics, response_ticket, expected_ticket, &lease, deadline, stop, &mut Vec::new())?;
    await_response_release(stream, metrics, response_ticket, deadline, stop)
}

#[cfg(test)]
fn await_response_release(
    stream: &mut UnixStream,
    metrics: &Metrics,
    response_ticket: u64,
    deadline: Instant,
    stop: &AtomicBool,
) -> ClientResult<()> {
    let released = receive_until(stream, metrics, deadline, stop)?
        .ok_or("Control v5 peer closed before response release")?;
    if released.descriptor.is_some() {
        return Err("Control v5 response-released frame carried a descriptor".into());
    }
    require_header(&released.payload, KIND_RESPONSE_RELEASED)?;
    let mut position = 6;
    let released_ticket = read_ticket(&released.payload, &mut position)?;
    if released_ticket != response_ticket || position != released.payload.len() {
        return Err("Control v5 released ticket or frame length is invalid".into());
    }
    Ok(())
}

fn await_response_release_into(
    stream: &mut UnixStream, buffer: &mut FrameBuffer, metrics: &Metrics,
    response_ticket: u64, deadline: Instant, stop: &AtomicBool,
) -> ClientResult<()> {
    let released = receive_into_until(stream, buffer, metrics, deadline, stop)?
        .ok_or(PeerClosed("Control v5 peer closed before response release"))?;
    if released.descriptor.is_some() {
        return Err("Control v5 response-released frame carried a descriptor".into());
    }
    require_header(released.payload, KIND_RESPONSE_RELEASED)?;
    let mut position = 6;
    let released_ticket = read_ticket(released.payload, &mut position)?;
    if released_ticket != response_ticket || position != released.payload.len() {
        return Err("Control v5 released ticket or frame length is invalid".into());
    }
    Ok(())
}
fn open_until(endpoint: &str, deadline: Instant, stop: &AtomicBool) -> ClientResult<UnixStream> {
    let stream = connect_until(endpoint, deadline, stop)?;
    manager_auth::verify(&stream, deadline, stop)?;
    Ok(stream)
}

fn known_route(client: &ManagedControlClient, target: &str) -> ClientResult<ControlRoute> {
    client.routes.get(target).cloned().ok_or_else(|| format!("no Control route is known for {target}").into())
}


/// Provider-ready preparation is completed only after installing kind8's map.
/// Preparation under an absolute deadline; automatic re-preparation passes the
/// deadline that also bounded its wait for Control to close the failed lane.
pub(super) fn prepare_until(
    client: &mut ManagedControlClient, target: &str, topic: &str,
    contract: PreparationContract, result_ready: bool, deadline: Instant,
) -> ClientResult<()> {
    let PreparationContract { request_capacity, response_capacity, .. } = contract;
    let metrics = client.orch.control_shm_metrics()?;
    let result = (|| -> ClientResult<()> {
        let wire_topic = encode_managed_source_topic(&client.source_subsystem_name, topic)?;
        let route = known_route(client, target)?;
        if let Some(channel) = client.production_channels.get_mut(target).and_then(|lanes| lanes.get_mut(topic)) {
            channel.wait_reclaimed(deadline)?;
        }
        // Repreparation is a fresh lane, never an in-place generation change.
        if let Some(lanes) = client.production_channels.get_mut(target) {
            lanes.remove(topic);
        }
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics))?;
        memory.prepare_outgoing(request_capacity)?;
        let stop = AtomicBool::new(false);
        let mut stream = open_until(&client.orch.local_endpoint(), deadline, &stop)?;
        let mut request = Vec::with_capacity(MAX_FRAME_BYTES);
        append_header(&mut request, KIND_PREPARE_REQ);
        append_string(&mut request, target);
        append_string(&mut request, &route.host);
        append_u16(&mut request, route.port);
        append_string(&mut request, &wire_topic);
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or("Control preparation deadline expired")?;
        append_u32(&mut request, remaining.as_millis().max(1).min(u32::MAX as u128) as u32);
        append_u32(&mut request, request_capacity as u32);
        append_u32(&mut request, response_capacity as u32);
        append_lease(&mut request, &memory, 0);
        send_until(&mut stream, &request, Some(memory.descriptor()), &metrics, deadline, &stop)?;
        let response = receive_until(&mut stream, &metrics, deadline, &stop)?
            .ok_or("Control preparation peer closed before readiness")?;
        require_header(&response.payload, KIND_PREPARE_RESP)?;
        let mut position = 6;
        let ok = read_u8(&response.payload, &mut position)?;
        let error = read_string(&response.payload, &mut position)?;
        if ok == 0 {
            let lease_present = read_u8(&response.payload, &mut position)?;
            if lease_present != 0 || position != response.payload.len() || response.descriptor.is_some() {
                return Err("malformed failed Control preparation response".into());
            }
            return Err(format!("Control preparation failed: {error}").into());
        }
        if ok != 1 || !error.is_empty() {
            return Err("malformed successful Control preparation response".into());
        }
        let lease = read_lease_fields(&response.payload, &mut position)?;
        if lease.length != 0 || position != response.payload.len() {
            return Err("Control preparation response must contain only a zero-length lease".into());
        }
        memory.prepare_incoming(lease.token, lease.capacity, response.descriptor, response_capacity)?;
        let mut channel = Channel::new(stream, memory, Arc::clone(&metrics), route, wire_topic, result_ready, true)?;
        channel.preparation = Some(contract);
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Control preparation deadline expired before readiness").into());
        }
        client.production_channels.entry(target.to_owned()).or_default().insert(topic.to_owned(), channel);
        Ok(())
    })();
    if let Err(error) = &result {
        metrics.record_error(error.as_ref());
    }
    result
}

#[allow(clippy::too_many_arguments)]
pub(super) fn transact_with_deadline(
    client: &mut ManagedControlClient, target: &str, topic: &str, payload: &[u8],
    timestamp_ns: i64, period_ms: f32, deadline_ms: f32, priority: Option<i32>,
    result_ready: bool, deadline: Instant,
) -> ClientResult<ControlResponse> {
    let metrics = client.orch.control_shm_metrics()?;
    let mut reclamation_barrier_failed = false;
    let result = (|| -> ClientResult<ControlResponse> {
        let stop = AtomicBool::new(false);
        if let Some(channel) = client.production_channels.get_mut(target).and_then(|lanes| lanes.get_mut(topic)) {
            if let Some(error) = &channel.failure {
                reclamation_barrier_failed = true;
                return Err(error.clone().into());
            }
            if channel.prepared && result_ready && !channel.result_ready {
                reclamation_barrier_failed = true;
                return Err("prepared Control lane did not select result-ready completion".into());
            }
            if let Err(error) = channel.wait_reclaimed(deadline) {
                reclamation_barrier_failed = true;
                return Err(error);
            }
        }
        if result_ready && client.production_channels.get(target).and_then(|lanes| lanes.get(topic))
            .is_some_and(|channel| !channel.prepared && !channel.result_ready)
        {
            client.production_channels.get_mut(target).expect("existing target lanes").remove(topic);
        }
        if !client.production_channels.get(target).is_some_and(|lanes| lanes.contains_key(topic)) {
            let wire_topic = encode_managed_source_topic(&client.source_subsystem_name, topic)?;
            let route = known_route(client, target)?;
            let memory = ConnectionMemory::new(Arc::clone(&metrics))?;
            let stream = open_until(&client.orch.local_endpoint(), deadline, &stop)?;
            client.production_channels.entry(target.to_owned()).or_default()
                .insert(topic.to_owned(), Channel::new(stream, memory, Arc::clone(&metrics), route, wire_topic, result_ready, false)?);
        }
        let channel = client.production_channels.get_mut(target).and_then(|lanes| lanes.get_mut(topic))
            .expect("inserted Control v5 channel");
        let (io, wire_topic, route) = channel.transaction_parts()?;
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut,
                UnpublishedDeadline("Control transaction deadline expired before request SHM write")).into());
        }
        let changed = io.memory.write(payload)?;
        let request = &mut io.request_buffer;
        request.clear();
        append_header(request, KIND_TRANSACT_REQ);
        append_string(request, target);
        append_string(request, &route.host);
        append_u16(request, route.port);
        append_string(request, wire_topic);
        append_i64(request, timestamp_ns);
        append_f32(request, period_ms);
        append_f32(request, deadline_ms);
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or_else(|| std::io::Error::new(
            std::io::ErrorKind::TimedOut, UnpublishedDeadline("Control transaction deadline expired before publication")))?;
        append_u32(request, remaining.as_millis().saturating_add(1).min(u32::MAX as u128) as u32);
        append_u8(request, priority.unwrap_or(0).clamp(0, 255) as u8);
        request.extend_from_slice(&(remaining.as_nanos().min(u64::MAX as u128) as u64).to_le_bytes());
        append_lease(request, &io.memory, payload.len());
        send_until(
            &mut io.stream,
            request,
            changed.then(|| io.memory.descriptor()),
            &metrics,
            deadline,
            &stop,
        )?;
        let response = receive_into_until(&mut io.stream, &mut io.receive_buffer, &metrics, deadline, &stop)?
            .ok_or(PeerClosed("Control v5 peer closed before reply"))?;
        require_header(response.payload, KIND_TRANSACT_RESP)?;
        let mut position = 6;
        let ok = read_u8(response.payload, &mut position)?;
        let status = read_u16(response.payload, &mut position)?;
        let timestamp_ns = read_i64(response.payload, &mut position)?;
        let error = read_string_view(response.payload, &mut position)?;
        if ok == 0 {
            let lease_present = read_u8(response.payload, &mut position)?;
            let inline_payload = read_bytes(response.payload, &mut position)?;
            if lease_present != 0 || !inline_payload.is_empty()
                || position != response.payload.len() || response.descriptor.is_some()
            {
                return Err("malformed failed Control v5 response".into());
            }
            return Err(format!("Control v5 runtime error: {error}").into());
        }
        if ok != 1 || !error.is_empty() {
            return Err("malformed successful Control v5 response status".into());
        }
        let lease = read_lease_view(response.payload, &mut position)?;
        let response_ticket = read_ticket(response.payload, &mut position)?;
        if position != response.payload.len() {
            return Err("Control v5 response has trailing data after its ticket".into());
        }
        let response_payload = io.memory.read(
            lease.token,
            lease.capacity,
            lease.length,
            response.descriptor,
        )?;
        let response = ControlResponse {
            timestamp_ns,
            status,
            payload: response_payload,
        };
        consume_response(
            &mut io.stream,
            &metrics,
            response_ticket,
            io.next_response_ticket,
            &lease,
            deadline,
            &stop,
            &mut io.request_buffer,
        )?;
        if result_ready {
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut,
                    "Control result-ready deadline expired before returning response").into());
            }
            channel.defer_release(response_ticket, deadline)?;
        } else {
            await_response_release_into(&mut io.stream, &mut io.receive_buffer, &metrics, response_ticket, deadline, &stop)?;
            io.next_response_ticket += 1;
        }
        Ok(response)
    })();
    if let Err(error) = &result {
        if !reclamation_barrier_failed {
            recovery::fail_lane(client, target, topic, error.as_ref(), &metrics);
        }
    }
    result // Never retry an uncertain request.
}

/// What a connection gets once its first request arrived and its peer was proven.
struct Lane {
    memory: ConnectionMemory,
    manager_verified: bool,
}

/// `broker` proves that the peer is Control; empty means the configured one.
fn serve_connection(
    mut stream: UnixStream,
    broker: &str,
    metrics: Arc<Metrics>,
    stop: Arc<AtomicBool>,
    handler: Arc<dyn Fn(ControlRequest) -> ControlResponse + Send + Sync + 'static>,
) -> ClientResult<()> {
    let mut prepared_identity: Option<(String, String)> = None;
    let mut output = Vec::with_capacity(MAX_FRAME_BYTES);
    let mut receive_buffer = FrameBuffer::new(MAX_FRAME_BYTES, false)?;
    let mut lane: Option<Lane> = None;
    let connected = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid descriptor entry.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 200) };
        if ready == 0 {
            if lane.is_none() && connected.elapsed() >= FIRST_REQUEST_GRACE {
                return Err("Control handler peer sent no request".into());
            }
            continue;
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        let frame_started = Instant::now();
        let Some(frame) = receive_into_until(&mut stream, &mut receive_buffer, &metrics,
            frame_started + Duration::from_secs(1), &stop)? else {
            return Ok(());
        };
        if frame.payload.get(5) == Some(&KIND_HANDLER_PREPARE_REQ) {
            require_header(frame.payload, KIND_HANDLER_PREPARE_REQ)?;
            if prepared_identity.is_some() {
                return Err("Control handler preparation requires a fresh lane".into());
            }
            let mut position = 6;
            let sender = read_string(frame.payload, &mut position)?;
            let topic = read_string(frame.payload, &mut position)?;
            let request_capacity = read_u32(frame.payload, &mut position)? as usize;
            let response_capacity = read_u32(frame.payload, &mut position)? as usize;
            let deadline = read_remaining_deadline(frame.payload, &mut position, frame_started)?;
            let lease = read_lease_fields(frame.payload, &mut position)?;
            if lease.length != 0 || position != frame.payload.len() {
                return Err("Control handler preparation requires only a zero-length request lease".into());
            }
            let Lane { memory, .. } = open_lane(&mut lane, &mut stream, broker, &metrics, deadline, &stop)?;
            memory.prepare_incoming(lease.token, lease.capacity, frame.descriptor, request_capacity)?;
            memory.prepare_outgoing(response_capacity)?;
            prepared_identity = Some((sender, topic));
            receive_buffer = FrameBuffer::new(8192, true)?;
            output.clear();
            append_header(&mut output, KIND_HANDLER_PREPARE_RESP);
            append_lease(&mut output, memory, 0);
            send_until(&mut stream, &output, Some(memory.descriptor()), &metrics, deadline, &stop)?;
            continue;
        }
        require_header(frame.payload, KIND_HANDLER_REQ)?;
        let mut position = 6;
        let sender = read_string(frame.payload, &mut position)?;
        let topic = read_string(frame.payload, &mut position)?;
        if prepared_identity.as_ref().is_some_and(|(bound_sender, bound_topic)| bound_sender != &sender || bound_topic != &topic) {
            return Err("prepared Control provider lane changed source or topic".into());
        }
        let timestamp_ns = read_i64(frame.payload, &mut position)?;
        let period_ms = read_f32(frame.payload, &mut position)?;
        let deadline_ms = read_f32(frame.payload, &mut position)?;
        let deadline = read_remaining_deadline(frame.payload, &mut position, frame_started)?;
        let Lane { memory, manager_verified } = open_lane(&mut lane, &mut stream, broker, &metrics, deadline, &stop)?;
        let payload = read_lease(frame.payload, &mut position, frame.descriptor, memory)?;
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "Control provider deadline expired before callback").into());
        }
        let response = handler(ControlRequest {
            sender,
            manager_verified: *manager_verified,
            topic,
            timestamp_ns,
            period_ms,
            deadline_ms,
            payload,
        });
        let changed = memory.write(&response.payload)?;
        output.clear();
        append_header(&mut output, KIND_HANDLER_RESP);
        append_u16(&mut output, response.status);
        append_i64(&mut output, response.timestamp_ns);
        append_lease(&mut output, memory, response.payload.len());
        send_until(
            &mut stream,
            &output,
            changed.then(|| memory.descriptor()),
            &metrics,
            deadline,
            &NEVER_STOPPED,
        )?;
    }
    Ok(())
}

/// The lane of this connection. A peer without the authority of Control never
/// takes one of the limited channels.
fn open_lane<'a>(
    lane: &'a mut Option<Lane>, stream: &mut UnixStream, broker: &str, metrics: &Arc<Metrics>,
    deadline: Instant, stop: &AtomicBool,
) -> ClientResult<&'a mut Lane> {
    if lane.is_none() {
        let manager_verified = manager_auth::verify_with(broker, stream, deadline, stop)?;
        match ConnectionMemory::new(Arc::clone(metrics)) {
            Ok(memory) => *lane = Some(Lane { memory, manager_verified }),
            Err(error) => {
                refuse_connection(stream, metrics, stop, &error.to_string())?;
                return Err(error);
            }
        }
    }
    Ok(lane.as_mut().expect("opened above"))
}

/// Tells the caller why this lane cannot be used.
fn refuse_connection(stream: &mut UnixStream, metrics: &Metrics, stop: &AtomicBool, reason: &str) -> ClientResult<()> {
    let mut output = Vec::new();
    append_header(&mut output, KIND_ERROR);
    append_string(&mut output, reason);
    send_until(stream, &output, None, metrics, Instant::now() + Duration::from_secs(1), stop)
}

// One completion notification per connection, including callback panic unwind.
// With panic=abort there is no unwind and the entire process terminates.
struct ConnectionCompletion {
    sender: std::sync::mpsc::Sender<usize>,
    index: usize,
}

impl Drop for ConnectionCompletion {
    fn drop(&mut self) {
        let _ = self.sender.send(self.index);
    }
}

fn join_connection(connection: JoinHandle<()>, log: &Logger) {
    if let Err(panic) = connection.join() {
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        log.error(LOG_ID, format!("Control SHM handler connection panicked: {message}"));
    }
}

pub(super) fn start_server(
    subsystem: &str,
    orch: ControlClient,
    bind_host: &str,
    requested_port: u16,
    log: Arc<Logger>,
    workers: Arc<Workers>,
    handler: Arc<dyn Fn(ControlRequest) -> ControlResponse + Send + Sync + 'static>,
) -> ClientResult<ManagedControlServer> {
    let metrics = orch.control_shm_metrics()?;
    let token = crate::shared_region::new_region_token()?;
    let endpoint = PathBuf::from(format!("/tmp/r2kernel-rust-{token}.sock"));
    let listener = UnixListener::bind(&endpoint)?;
    let registration = (|| {
        apply_local_ipc_socket_policy(&endpoint)?;
        listener.set_nonblocking(true)?;
        orch.at_start(
            || orch.register_control_handler(subsystem, endpoint.to_string_lossy().as_ref(), bind_host, requested_port),
            |message| log.info("Registration", message),
        )
    })();
    let registration = match registration {
        Ok(value) => value,
        Err(error) => {
            let _ = std::fs::remove_file(&endpoint);
            return Err(error);
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let accept = move || {
        let (finished_sender, finished_receiver) = std::sync::mpsc::channel();
        let mut connections: BTreeMap<usize, JoinHandle<()>> = BTreeMap::new();
        let mut next_connection = 0usize;
        let mut is_failing = false;
        while !stop_thread.load(Ordering::Relaxed) {
            for index in finished_receiver.try_iter() {
                if let Some(connection) = connections.remove(&index) {
                    join_connection(connection, &log);
                }
            }
            match listener.accept() {
                Ok((mut stream, _)) => {
                    is_failing = false;
                    let broker = orch.broker_socket();
                    let (workers, metrics, stop, handler, lane_log) = (
                        Arc::clone(&workers),
                        Arc::clone(&metrics),
                        Arc::clone(&stop_thread),
                        Arc::clone(&handler),
                        Arc::clone(&log),
                    );
                    let finished = finished_sender.clone();
                    let index = next_connection;
                    next_connection += 1;
                    let spawned = thread::Builder::new().name("r2k-control-lane".into()).spawn(move || {
                        let _completion = ConnectionCompletion { sender: finished, index };
                        let (_active, scheduled) = workers.enter();
                        let result = match scheduled {
                            Ok(()) => serve_connection(stream, &broker, Arc::clone(&metrics), stop, handler),
                            Err(error) => refuse_connection(&mut stream, &metrics, &stop, &error).and(Err(error.into())),
                        };
                        if let Err(error) = result
                        {
                            metrics.record_error(error.as_ref());
                            lane_log.error(LOG_ID, format!("Control SHM handler connection closed: {error}"));
                        }
                    });
                    match spawned {
                        Ok(connection) => { connections.insert(index, connection); }
                        Err(error) => log.error(LOG_ID, format!("Control SHM handler refused a connection: {error}")),
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10))
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    // The subsystem is reached only through this listener, so it goes on.
                    if !std::mem::replace(&mut is_failing, true) {
                        log.error(LOG_ID, format!("Control SHM handler listener failed and tries again: {error}"));
                    }
                    thread::sleep(LISTENER_PAUSE);
                }
            }
        }
        // Whoever waits to be accepted learns the end at once.
        drop(listener);
        for (_, connection) in connections {
            join_connection(connection, &log);
        }
    };
    let thread = match thread::Builder::new().name("r2k-control-server".into()).spawn(accept) {
        Ok(thread) => thread,
        Err(error) => {
            let _ = std::fs::remove_file(&endpoint);
            return Err(error.into());
        }
    };
    Ok(ManagedControlServer {
        registration: HandlerRegistration::new(
            subsystem,
            &endpoint,
            bind_host,
            requested_port,
            registration.control_port,
        ),
        stop,
        thread: Some(thread),
        endpoint,
    })
}

#[cfg(test)]
#[path = "control_shm_transport_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "control_handler_server_tests.rs"]
mod server_tests;

#[cfg(test)]
#[path = "control_result_completion_tests.rs"]
pub(crate) mod result_completion_tests;

#[cfg(test)]
#[path = "control_shm_lane_recovery_tests.rs"]
mod lane_recovery_tests;
