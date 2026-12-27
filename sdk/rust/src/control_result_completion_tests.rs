//! Real Unix socket tests through the public managed Control API.
use super::*;
use crate::control::ControlConfig;
use std::sync::mpsc;
use std::os::fd::AsFd;

/// Socket protocol fixtures deliberately opt into development peer authority in
/// a child process, never mutating process-global policy alongside other tests.
pub(crate) fn development_peer_fixture_child() -> bool {
    if std::env::var("R2KERNEL_RESOURCE_SERVICE_MODE").ok().as_deref() == Some("disabled") {
        return false;
    }
    let current = thread::current();
    let name = current.name().expect("named Rust test thread");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact"]).env("R2KERNEL_RESOURCE_SERVICE_MODE", "disabled")
        .status().unwrap();
    assert!(status.success(), "development socket fixture failed: {name}");
    true
}

/// Shorter calls with relative limits.
impl ManagedControlClient {
    /// Names the address of a target and forgets every lane to it.
    pub(crate) fn connect(&mut self, target: &str, host: &str, port: u16) -> ClientResult<()> {
        self.production_channels.remove(target);
        self.set_route(target, ControlRoute { host: host.into(), port });
        Ok(())
    }

    pub(crate) fn prepare_control(
        &mut self, target: &str, topic: &str, request: usize, response: usize, timeout_ms: u64, result_ready: bool,
    ) -> ClientResult<()> {
        let timeout = Duration::from_millis(timeout_ms);
        self.prepare_until(target, topic, request, response, timeout, result_ready, Instant::now() + timeout)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transact(
        &mut self, target: &str, topic: &str, payload: &[u8], timestamp_ns: i64, period_ms: f32, deadline_ms: f32,
        priority: Option<i32>,
    ) -> ClientResult<ControlResponse> {
        self.transact_until(target, topic, payload, timestamp_ns, period_ms, deadline_ms, priority, false,
            Instant::now() + Duration::from_secs_f32(deadline_ms / 1000.0))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transact_result_ready(
        &mut self, target: &str, topic: &str, payload: &[u8], timestamp_ns: i64, period_ms: f32, deadline_ms: f32,
        priority: Option<i32>,
    ) -> ClientResult<ControlResponse> {
        self.transact_until(target, topic, payload, timestamp_ns, period_ms, deadline_ms, priority, true,
            Instant::now() + Duration::from_secs_f32(deadline_ms / 1000.0))
    }

    pub(crate) fn wait_control_reclaimed(&mut self, target: &str, topic: &str, timeout_ms: u64) -> ClientResult<()> {
        self.wait_reclaimed_until(target, topic, Instant::now() + Duration::from_millis(timeout_ms))
    }
}

pub(crate) struct Fixture {
    pub(crate) client: ManagedControlClient,
    pub(crate) listener: UnixListener,
    pub(crate) metrics: Arc<Metrics>,
    root: PathBuf,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        use std::sync::atomic::AtomicUsize;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!("r2-rust-result-{}-{}",
            std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&root).unwrap();
        let endpoint = root.join("lane.sock");
        let control = root.join("registration.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        let registration_listener = UnixListener::bind(&control).unwrap();
        let response = json!({
            "res": "ok",
            "control_local_endpoint": endpoint,
            "control_local_payload_policy": "forwarded_shm_v5",
            "control_local_protocol": "binary_shm_v5",
            "control_shm_min_region_bytes": 4096,
            "control_shared_buffer_slot_size": 2 * 1024 * 1024,
            "control_shm_max_channels": 8,
            "control_shm_max_owned_bytes": 16 * 1024 * 1024,
            "control_shm_max_mapped_bytes": 16 * 1024 * 1024,
        });
        let registration_worker = thread::spawn(move || {
            let (mut stream, _) = registration_listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            assert_eq!(serde_json::from_slice::<JsonValue>(&request).unwrap()["cmd"], "register_subsystem");
            stream.write_all(&serde_json::to_vec(&response).unwrap()).unwrap();
        });
        let orch = ControlClient::new(ControlConfig::unverified(control));
        orch.register_subsystem("component.result", None).unwrap();
        registration_worker.join().unwrap();
        let metrics = orch.control_shm_metrics().unwrap();
        let mut client = ManagedControlClient::new(orch, "component.result".into());
        client.connect("target", "127.0.0.1", 1234).unwrap();
        client.connect("other-target", "127.0.0.1", 5678).unwrap();
        Self { client, listener, metrics, root }
    }

    pub(crate) fn take_client(&mut self) -> ManagedControlClient {
        let replacement = ManagedControlClient::new(self.client.orch.clone(), "unused".into());
        std::mem::replace(&mut self.client, replacement)
    }

    fn result(&mut self, target: &str, topic: &str, payload: &[u8], deadline: f32) -> ClientResult<ControlResponse> {
        self.client.transact_result_ready(target, topic, payload, 42, 1.0, deadline, None)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.client.production_channels.clear();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(crate) struct Peer {
    pub(crate) stream: UnixStream,
    memory: ConnectionMemory,
    pub(crate) metrics: Arc<Metrics>,
}
impl Peer {
    pub(crate) fn accept(listener: &UnixListener, metrics: Arc<Metrics>) -> Self {
        let (stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        Self { stream, memory: ConnectionMemory::new(Arc::clone(&metrics)).unwrap(), metrics }
    }

    pub(crate) fn prepare(&mut self) -> (usize, usize) {
        let request = receive(&mut self.stream, &self.metrics).unwrap().unwrap();
        require_header(&request.payload, KIND_PREPARE_REQ).unwrap();
        let mut position = 6;
        assert_eq!(read_string(&request.payload, &mut position).unwrap(), "target");
        read_string(&request.payload, &mut position).unwrap();
        read_u16(&request.payload, &mut position).unwrap();
        read_string(&request.payload, &mut position).unwrap();
        assert!(read_u32(&request.payload, &mut position).unwrap() > 0);
        let request_capacity = read_u32(&request.payload, &mut position).unwrap() as usize;
        let response_capacity = read_u32(&request.payload, &mut position).unwrap() as usize;
        let lease = read_lease_fields(&request.payload, &mut position).unwrap();
        assert_eq!(lease.length, 0);
        assert_eq!(position, request.payload.len());
        self.memory.prepare_incoming(lease.token, lease.capacity, request.descriptor, request_capacity).unwrap();
        self.memory.prepare_outgoing(response_capacity).unwrap();
        let mut response = Vec::new();
        append_header(&mut response, KIND_PREPARE_RESP);
        append_u8(&mut response, 1);
        append_string(&mut response, "");
        append_lease(&mut response, &self.memory, 0);
        send(&mut self.stream, &response, Some(self.memory.descriptor()), &self.metrics).unwrap();
        (request_capacity, response_capacity)
    }

    fn exchange(&mut self, ticket: u64, output: &[u8]) -> (Lease, Vec<u8>) {
        let answered = self.answer(ticket, output, Duration::ZERO);
        let consumed = receive(&mut self.stream, &self.metrics).unwrap().unwrap();
        require_header(&consumed.payload, KIND_RESPONSE_CONSUMED).unwrap();
        assert!(consumed.descriptor.is_none());
        let mut position = 6;
        assert_eq!(read_ticket(&consumed.payload, &mut position).unwrap(), ticket);
        let lease = read_lease_fields(&consumed.payload, &mut position).unwrap();
        assert_eq!(lease.token, self.memory.token());
        assert_eq!(lease.length, output.len());
        assert_eq!(position, consumed.payload.len());
        answered
    }

    /// Receives one request and answers it after `delay`, without waiting for
    /// RESPONSE_CONSUMED. Returns the request lease and payload.
    fn answer(&mut self, ticket: u64, output: &[u8], delay: Duration) -> (Lease, Vec<u8>) {
        let request = receive(&mut self.stream, &self.metrics).unwrap().unwrap();
        require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
        let mut position = 6;
        let _target = read_string(&request.payload, &mut position).unwrap();
        let _host = read_string(&request.payload, &mut position).unwrap();
        read_u16(&request.payload, &mut position).unwrap();
        let _topic = read_string(&request.payload, &mut position).unwrap();
        read_i64(&request.payload, &mut position).unwrap();
        read_f32(&request.payload, &mut position).unwrap();
        read_f32(&request.payload, &mut position).unwrap();
        read_u32(&request.payload, &mut position).unwrap();
        read_u8(&request.payload, &mut position).unwrap();
        let remaining_ns = read_ticket(&request.payload, &mut position).unwrap();
        assert!(remaining_ns > 0);
        let request_lease = read_lease_fields(&request.payload, &mut position).unwrap();
        assert_eq!(position, request.payload.len());
        let input = self.memory.read(request_lease.token.clone(), request_lease.capacity,
            request_lease.length, request.descriptor).unwrap();
        thread::sleep(delay);
        let changed = self.memory.write(output).unwrap();
        let mut response = Vec::new();
        append_header(&mut response, KIND_TRANSACT_RESP);
        append_u8(&mut response, 1);
        append_u16(&mut response, 7);
        append_i64(&mut response, 99);
        append_string(&mut response, "");
        append_lease(&mut response, &self.memory, output.len());
        append_ticket(&mut response, ticket);
        send(&mut self.stream, &response, changed.then(|| self.memory.descriptor()), &self.metrics).unwrap();
        (request_lease, input)
    }

    pub(crate) fn exchange_payload(&mut self, ticket: u64, output: &[u8]) -> Vec<u8> {
        self.exchange(ticket, output).1
    }

    pub(crate) fn answer_payload(&mut self, ticket: u64, output: &[u8], delay: Duration) -> Vec<u8> {
        self.answer(ticket, output, delay).1
    }

    pub(crate) fn release(&mut self, ticket: u64, fault: &str) -> ClientResult<()> {
        let mut release = Vec::new();
        append_header(&mut release, KIND_RESPONSE_RELEASED);
        append_ticket(&mut release, ticket);
        if fault == "trailing" { release.push(0); }
        if fault == "descriptor" {
            send(&mut self.stream, &release, Some(self.memory.descriptor()), &self.metrics)
        } else {
            send(&mut self.stream, &release, None, &self.metrics)
        }
    }
}

#[test]
fn result_ready_returns_owned_copy_and_barrier_prevents_early_reuse() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let (release, proceed) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        let (request_lease, original) = peer.exchange(1, b"owned response");
        assert_eq!(original, b"first request");
        proceed.recv().unwrap();
        // The caller's short barrier timeout must not rewrite the request mapping.
        assert_eq!(peer.memory.read(request_lease.token, request_lease.capacity,
            request_lease.length, None).unwrap(), b"first request");
        peer.memory.write(b"changed bytes!").unwrap();
        peer.release(1, "valid").unwrap();
        let (_, second) = peer.exchange(2, b"second response");
        assert_eq!(second, b"second request");
        peer.release(2, "valid").unwrap();
        assert_eq!(peer.exchange(3, b"third response").1, b"third request");
        peer.release(3, "valid").unwrap();
    });
    let response = fixture.result("target", "topic", b"first request", 1500.0).unwrap();
    assert_eq!(response.payload, b"owned response");
    assert_eq!((response.timestamp_ns, response.status), (99, 7));
    let writes = fixture.metrics.snapshot()["payload_writes"].clone();
    assert!(fixture.client.wait_control_reclaimed("target", "topic", 10).is_err());
    assert!(fixture.result("target", "topic", b"forbidden write", 20.0).is_err());
    assert_eq!(fixture.metrics.snapshot()["payload_writes"], writes);
    release.send(()).unwrap();
    let second = fixture.client.transact("target", "topic", b"second request", 43, 1.0, 1000.0, None).unwrap();
    assert_eq!(second.payload, b"second response");
    assert_eq!(fixture.result("target", "topic", b"third request", 1000.0).unwrap().payload, b"third response");
    fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap();
    assert_eq!(response.payload, b"owned response");
    peer.join().unwrap();
    fixture.client.production_channels.clear();
    assert_eq!(fixture.metrics.snapshot()["active_channels"], 0);
    assert_eq!(fixture.metrics.snapshot()["owned_bytes"], 0);
    assert_eq!(fixture.metrics.snapshot()["mapped_bytes"], 0);
}

#[test]
fn result_ready_release_faults_are_sticky_and_discard_socket() {
    if development_peer_fixture_child() { return; }
    for fault in ["wrong_ticket", "trailing", "descriptor", "missing", "late"] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let (close, closed) = mpsc::channel();
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, metrics);
            peer.exchange(1, b"valid response");
            if fault == "late" {
                closed.recv().unwrap();
                let _ = peer.release(1, "valid");
            } else if fault != "missing" {
                peer.release(if fault == "wrong_ticket" { 2 } else { 1 }, fault).unwrap();
            }
            // Failed release closes the socket; no request can be replayed.
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
        });
        let response = fixture.result("target", "topic", b"request", 200.0).unwrap();
        assert_eq!(response.payload, b"valid response");
        let before = Instant::now();
        let first = fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap_err().to_string();
        assert!(before.elapsed() < Duration::from_millis(800), "release reader must keep the original transaction deadline");
        assert!(first.contains("response reclamation failed"), "{fault}: {first}");
        let second = fixture.result("target", "topic", b"never sent", 1000.0).unwrap_err().to_string();
        assert_eq!(first, second);
        assert_eq!(fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap_err().to_string(), first);
        if fault == "late" { close.send(()).unwrap(); }
        assert_eq!(response.payload, b"valid response");
        peer.join().unwrap();
        assert_eq!(fixture.metrics.snapshot()["active_channels"], 0);
        assert_eq!(fixture.metrics.snapshot()["mapped_bytes"], 0);
    }
}

#[test]
fn result_ready_other_lanes_and_targets_progress_while_release_is_pending() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let (release, proceed) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut pending = Peer::accept(&listener, Arc::clone(&metrics));
        pending.exchange(1, b"pending");
        for _ in 0..2 {
            let mut independent = Peer::accept(&listener, Arc::clone(&metrics));
            independent.exchange(1, b"independent");
            independent.release(1, "valid").unwrap();
        }
        proceed.recv().unwrap();
        pending.release(1, "valid").unwrap();
    });
    assert_eq!(fixture.result("target", "topic-a", b"a", 1500.0).unwrap().payload, b"pending");
    for (target, topic) in [("target", "topic-b"), ("other-target", "topic-a")] {
        assert_eq!(fixture.result(target, topic, b"b", 1000.0).unwrap().payload, b"independent");
        fixture.client.wait_control_reclaimed(target, topic, 1000).unwrap();
    }
    release.send(()).unwrap();
    fixture.client.wait_control_reclaimed("target", "topic-a", 1000).unwrap();
    peer.join().unwrap();
}

#[test]
fn result_ready_rebind_and_drop_cancel_pending_reader_and_release_resources() {
    if development_peer_fixture_child() { return; }
    for rebind in [true, false] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, metrics);
            peer.exchange(1, b"valid response");
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
        });
        let response = fixture.result("target", "topic", b"request", 30_000.0).unwrap();
        let before = Instant::now();
        if rebind {
            fixture.client.connect("target", "127.0.0.2", 4321).unwrap();
        } else {
            drop(fixture.take_client());
        }
        assert!(before.elapsed() < Duration::from_secs(1));
        assert_eq!(response.payload, b"valid response");
        peer.join().unwrap();
        let snapshot = fixture.metrics.snapshot();
        assert_eq!(snapshot["active_channels"], 0);
        assert_eq!(snapshot["owned_bytes"], 0);
        assert_eq!(snapshot["mapped_bytes"], 0);
    }
}

#[test]
fn production_caller_rejects_v4_responses_before_mapping() {
    if development_peer_fixture_child() { return; }
    for preparation in [false, true] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, super::tests::metrics());
            let request = receive(&mut peer.stream, &peer.metrics).unwrap().unwrap();
            require_header(&request.payload, if preparation { KIND_PREPARE_REQ } else { KIND_TRANSACT_REQ }).unwrap();
            peer.memory.write(b"reply").unwrap();
            let mut response = Vec::new();
            append_header(&mut response, if preparation { KIND_PREPARE_RESP } else { KIND_TRANSACT_RESP });
            response[4] = 4;
            append_u8(&mut response, 1);
            if !preparation {
                append_u16(&mut response, 0);
                append_i64(&mut response, 1);
            }
            append_string(&mut response, "");
            append_lease(&mut response, &peer.memory, if preparation { 0 } else { 5 });
            if !preparation { append_ticket(&mut response, 1); }
            send(&mut peer.stream, &response, Some(peer.memory.descriptor()), &peer.metrics).unwrap();
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
        });
        let before = fixture.metrics.snapshot();
        let error = if preparation {
            fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap_err()
        } else {
            fixture.result("target", "topic", b"request", 1000.0).unwrap_err()
        };
        assert!(error.to_string().contains("incompatible Control v5 frame"));
        assert!(fixture.client.production_channels.is_empty());
        assert_eq!(before["mapping_opens"], fixture.metrics.snapshot()["mapping_opens"]);
        assert_eq!(before["payload_reads"], fixture.metrics.snapshot()["payload_reads"]);
        peer.join().unwrap();
    }
}

#[test]
fn failed_preparation_preserves_manager_cause_and_rejects_malformed_lease() {
    if development_peer_fixture_child() { return; }
    for fault in ["valid", "lease", "trailing", "descriptor"] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, super::tests::metrics());
            let request = receive(&mut peer.stream, &peer.metrics).unwrap().unwrap();
            require_header(&request.payload, KIND_PREPARE_REQ).unwrap();
            let mut response = Vec::new();
            append_header(&mut response, KIND_PREPARE_RESP);
            append_u8(&mut response, 0);
            append_string(&mut response, "manager rejected preparation: provider unavailable");
            append_u8(&mut response, if fault == "lease" { 1 } else { 0 });
            if fault == "trailing" { response.push(0); }
            if fault == "descriptor" { peer.memory.write(&[]).unwrap(); }
            send(&mut peer.stream, &response,
                (fault == "descriptor").then(|| peer.memory.descriptor()), &peer.metrics).unwrap();
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
        });
        let error = fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap_err().to_string();
        if fault == "valid" {
            assert_eq!(error, "Control preparation failed: manager rejected preparation: provider unavailable");
        } else {
            assert!(error.contains("malformed failed Control preparation response"), "{error}");
        }
        assert!(fixture.client.production_channels.is_empty());
        assert_eq!(fixture.metrics.snapshot()["mapping_opens"], 0);
        peer.join().unwrap();
    }
}

#[test]
fn result_ready_rejects_zero_wrong_and_exhausted_response_ticket_before_consumed() {
    if development_peer_fixture_child() { return; }
    for ticket in [0, 2, u64::MAX] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, metrics);
            let request = receive(&mut peer.stream, &peer.metrics).unwrap().unwrap();
            require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
            peer.memory.write(b"response").unwrap();
            let mut response = Vec::new();
            append_header(&mut response, KIND_TRANSACT_RESP);
            append_u8(&mut response, 1);
            append_u16(&mut response, 0);
            append_i64(&mut response, 99);
            append_string(&mut response, "");
            append_lease(&mut response, &peer.memory, 8);
            append_ticket(&mut response, ticket);
            send(&mut peer.stream, &response, Some(peer.memory.descriptor()), &peer.metrics).unwrap();
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
        });
        assert!(fixture.result("target", "topic", b"request", 1000.0).unwrap_err().to_string().contains("ticket"));
        assert!(fixture.client.production_channels.is_empty());
        peer.join().unwrap();
        assert_eq!(fixture.metrics.snapshot()["active_channels"], 0);
    }
}

#[test]
fn prepared_public_control_reuses_declared_regions_and_result_ready_worker() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let (release, proceed) = mpsc::channel();
    let (prepared, preparation_finished) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        assert_eq!(peer.prepare(), (8, 8));
        prepared.send(()).unwrap();
        assert_eq!(peer.exchange_payload(1, b"owned"), b"request");
        proceed.recv().unwrap();
        peer.release(1, "").unwrap();
        assert_eq!(peer.exchange_payload(2, b"again"), b"second");
        peer.release(2, "").unwrap();
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, true).unwrap();
    // The peer updates its send counters after writing the preparation reply.
    preparation_finished.recv_timeout(Duration::from_secs(2)).unwrap();
    let before = fixture.metrics.snapshot();
    let response = fixture.result("target", "topic", b"request", 1000.0).unwrap();
    assert_eq!(response.payload, b"owned");
    assert!(fixture.client.wait_control_reclaimed("target", "topic", 10).is_err());
    release.send(()).unwrap();
    fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap();
    assert_eq!(fixture.result("target", "topic", b"second", 1000.0).unwrap().payload, b"again");
    fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap();
    peer.join().unwrap();
    let after = fixture.metrics.snapshot();
    for field in ["regions_created", "region_resizes", "mapping_opens", "fd_sent", "fd_received", "channels_opened"] {
        assert_eq!(before[field], after[field], "prepared transaction changed {field}");
    }
}

#[test]
fn prepared_public_control_capacity_error_is_explicit_and_never_replays() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        assert_eq!(peer.prepare(), (8, 8));
        assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    let before = fixture.metrics.snapshot();
    let error = fixture.client.transact("target", "topic", b"123456789", 1, 1.0, 1000.0, None).unwrap_err();
    assert!(error.to_string().contains("declared payload capacity"));
    let error = fixture.client.transact("target", "topic", b"valid", 1, 1.0, 1000.0, None).unwrap_err();
    assert!(error.to_string().contains("reprepare"));
    assert_eq!(before["regions_created"], fixture.metrics.snapshot()["regions_created"]);
    peer.join().unwrap();
}

#[test]
fn preparation_timeout_cannot_return_readiness_without_provider_reply() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let peer = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        read_frame(&stream, Instant::now() + Duration::from_secs(5), &AtomicBool::new(false)).unwrap().unwrap();
        thread::sleep(Duration::from_millis(60));
    });
    let error = fixture.client.prepare_control("target", "topic", 8, 8, 20, false).unwrap_err();
    assert!(error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut));
    assert!(fixture.client.production_channels.is_empty());
    peer.join().unwrap();
}

#[test]
fn public_preparation_completes_provider_mapping_without_callback_or_first_tx_growth() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let callback_count = Arc::clone(&callbacks);
    let manager = thread::spawn(move || {
        let (mut caller, _) = listener.accept().unwrap();
        let (mut provider, handler_stream) = UnixStream::pair().unwrap();
        let handler_metrics = Arc::clone(&metrics);
        let handler = thread::spawn(move || {
            serve_connection(handler_stream, "", handler_metrics, Arc::new(AtomicBool::new(false)),
                Arc::new(move |request| {
                    callback_count.fetch_add(1, Ordering::Relaxed);
                    ControlResponse { timestamp_ns: request.timestamp_ns, status: 0, payload: request.payload }
                })).unwrap();
        });
        let mut requests = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        let mut responses = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        let prep = receive(&mut caller, &metrics).unwrap().unwrap();
        require_header(&prep.payload, KIND_PREPARE_REQ).unwrap();
        let mut position = 6;
        assert_eq!(read_string(&prep.payload, &mut position).unwrap(), "target");
        read_string(&prep.payload, &mut position).unwrap();
        read_u16(&prep.payload, &mut position).unwrap();
        let wire_topic = read_string(&prep.payload, &mut position).unwrap();
        read_u32(&prep.payload, &mut position).unwrap();
        let request_capacity = read_u32(&prep.payload, &mut position).unwrap();
        let response_capacity = read_u32(&prep.payload, &mut position).unwrap();
        let request_lease = read_lease_fields(&prep.payload, &mut position).unwrap();
        assert_eq!(position, prep.payload.len());
        assert_eq!(request_lease.length, 0);
        let request_fd = prep.descriptor.unwrap();
        requests.prepare_incoming(request_lease.token.clone(), request_lease.capacity,
            Some(request_fd.try_clone().unwrap()), request_capacity as usize).unwrap();
        let mut frame = Vec::new();
        append_header(&mut frame, KIND_HANDLER_PREPARE_REQ);
        append_string(&mut frame, "component.result");
        append_string(&mut frame, "topic");
        append_u32(&mut frame, request_capacity);
        append_u32(&mut frame, response_capacity);
        frame.extend_from_slice(&1_000_000_000u64.to_le_bytes());
        append_lease_fields(&mut frame, &request_lease);
        send(&mut provider, &frame, Some(request_fd.as_fd()), &metrics).unwrap();
        let prepared = receive(&mut provider, &metrics).unwrap().unwrap();
        require_header(&prepared.payload, KIND_HANDLER_PREPARE_RESP).unwrap();
        let mut position = 6;
        let response_lease = read_lease_fields(&prepared.payload, &mut position).unwrap();
        assert_eq!(response_lease.length, 0);
        assert_eq!(position, prepared.payload.len());
        let response_fd = prepared.descriptor.unwrap();
        responses.prepare_incoming(response_lease.token.clone(), response_lease.capacity,
            Some(response_fd.try_clone().unwrap()), response_capacity as usize).unwrap();
        frame.clear();
        append_header(&mut frame, KIND_PREPARE_RESP);
        append_u8(&mut frame, 1);
        append_string(&mut frame, "");
        append_lease_fields(&mut frame, &response_lease);
        send(&mut caller, &frame, Some(response_fd.as_fd()), &metrics).unwrap();

        for ticket in 1..=2 {
            let request = receive(&mut caller, &metrics).unwrap().unwrap();
            assert!(request.descriptor.is_none(), "first prepared TX repeated the request FD");
            require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
            let mut position = 6;
            read_string(&request.payload, &mut position).unwrap();
            read_string(&request.payload, &mut position).unwrap();
            read_u16(&request.payload, &mut position).unwrap();
            assert_eq!(read_string(&request.payload, &mut position).unwrap(), wire_topic);
            let timestamp = read_i64(&request.payload, &mut position).unwrap();
            let period = read_f32(&request.payload, &mut position).unwrap();
            let deadline = read_f32(&request.payload, &mut position).unwrap();
            read_u32(&request.payload, &mut position).unwrap();
            read_u8(&request.payload, &mut position).unwrap();
            assert!(read_ticket(&request.payload, &mut position).unwrap() > 0);
            let lease = read_lease_fields(&request.payload, &mut position).unwrap();
            assert_eq!(lease.token, request_lease.token);
            assert_eq!(position, request.payload.len());
            requests.read(&lease.token, lease.capacity, lease.length, None).unwrap();
            frame.clear();
            append_header(&mut frame, KIND_HANDLER_REQ);
            append_string(&mut frame, "component.result");
            append_string(&mut frame, "topic");
            append_i64(&mut frame, timestamp);
            append_f32(&mut frame, period);
            append_f32(&mut frame, deadline);
            frame.extend_from_slice(&1_000_000_000u64.to_le_bytes());
            append_lease_fields(&mut frame, &lease);
            send(&mut provider, &frame, None, &metrics).unwrap();
            let response = receive(&mut provider, &metrics).unwrap().unwrap();
            assert!(response.descriptor.is_none(), "first prepared TX repeated the response FD");
            require_header(&response.payload, KIND_HANDLER_RESP).unwrap();
            let mut position = 6;
            let status = read_u16(&response.payload, &mut position).unwrap();
            let timestamp = read_i64(&response.payload, &mut position).unwrap();
            let lease = read_lease_fields(&response.payload, &mut position).unwrap();
            assert_eq!(lease.token, response_lease.token);
            responses.read(&lease.token, lease.capacity, lease.length, None).unwrap();
            frame.clear();
            append_header(&mut frame, KIND_TRANSACT_RESP);
            append_u8(&mut frame, 1);
            append_u16(&mut frame, status);
            append_i64(&mut frame, timestamp);
            append_string(&mut frame, "");
            append_lease_fields(&mut frame, &lease);
            append_ticket(&mut frame, ticket);
            send(&mut caller, &frame, None, &metrics).unwrap();
            let consumed = receive(&mut caller, &metrics).unwrap().unwrap();
            require_header(&consumed.payload, KIND_RESPONSE_CONSUMED).unwrap();
            let mut position = 6;
            assert_eq!(read_ticket(&consumed.payload, &mut position).unwrap(), ticket);
            assert_eq!(read_lease_fields(&consumed.payload, &mut position).unwrap(), lease);
            frame.clear();
            append_header(&mut frame, KIND_RESPONSE_RELEASED);
            append_ticket(&mut frame, ticket);
            send(&mut caller, &frame, None, &metrics).unwrap();
        }
        drop(provider);
        handler.join().unwrap();
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    assert_eq!(callbacks.load(Ordering::Relaxed), 0, "preparation executed the application callback");
    let before = fixture.metrics.snapshot();
    let first = fixture.client.transact("target", "topic", b"first", 1, 1.0, 1000.0, None).unwrap();
    let second = fixture.client.transact("target", "topic", b"second", 2, 1.0, 1000.0, None).unwrap();
    assert_eq!(first.payload, b"first");
    assert_eq!(second.payload, b"second");
    assert_eq!(callbacks.load(Ordering::Relaxed), 2);
    let after = fixture.metrics.snapshot();
    for field in ["regions_created", "region_resizes", "mapping_opens", "channels_opened"] {
        assert_eq!(before[field], after[field], "prepared first TX changed {field}");
    }
    manager.join().unwrap();
}

#[test]
fn prepared_response_rejects_generation_and_exact_capacity_changes_before_mapping() {
    if development_peer_fixture_child() { return; }
    for fault in ["generation", "capacity"] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let peer = thread::spawn(move || {
            let mut peer = Peer::accept(&listener, metrics);
            peer.prepare();
            let request = receive(&mut peer.stream, &peer.metrics).unwrap().unwrap();
            require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
            peer.memory.write(b"reply").unwrap();
            let mut response = Vec::new();
            append_header(&mut response, KIND_TRANSACT_RESP);
            append_u8(&mut response, 1);
            append_u16(&mut response, 0);
            append_i64(&mut response, 1);
            append_string(&mut response, "");
            let lease = Lease {
                token: if fault == "generation" { "replaced-generation".into() } else { peer.memory.token().into() },
                index: 0, capacity: peer.memory.capacity(), count: 1,
                length: if fault == "capacity" { 9 } else { 5 },
            };
            append_lease_fields(&mut response, &lease);
            append_ticket(&mut response, 1);
            send(&mut peer.stream, &response, None, &peer.metrics).unwrap();
            assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none(),
                "invalid prepared response was acknowledged");
        });
        fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
        let before = fixture.metrics.snapshot();
        let error = fixture.client.transact("target", "topic", b"request", 1, 1.0, 1000.0, None).unwrap_err();
        assert!(error.to_string().contains("generation") || error.to_string().contains("declared payload capacity"));
        assert_eq!(before["mapping_opens"], fixture.metrics.snapshot()["mapping_opens"]);
        peer.join().unwrap();
    }
}

#[test]
fn provider_preparation_rejects_rebound_source_without_callback() {
    if development_peer_fixture_child() { return; }
    let metrics = super::tests::metrics();
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let callback_count = Arc::clone(&callbacks);
    let (mut caller, provider) = UnixStream::pair().unwrap();
    let provider_metrics = Arc::clone(&metrics);
    let handler = thread::spawn(move || {
        serve_connection(provider, "",
            provider_metrics, Arc::new(AtomicBool::new(false)), Arc::new(move |request| {
                callback_count.fetch_add(1, Ordering::Relaxed);
                ControlResponse { timestamp_ns: 0, status: 0, payload: request.payload }
            }))
    });
    let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
    memory.prepare_outgoing(8).unwrap();
    let mut request = Vec::new();
    append_header(&mut request, KIND_HANDLER_PREPARE_REQ);
    append_string(&mut request, "source-a");
    append_string(&mut request, "topic");
    append_u32(&mut request, 8);
    append_u32(&mut request, 8);
    request.extend_from_slice(&1_000_000_000u64.to_le_bytes());
    append_lease(&mut request, &memory, 0);
    send(&mut caller, &request, Some(memory.descriptor()), &metrics).unwrap();
    let prepared = receive(&mut caller, &metrics).unwrap().unwrap();
    require_header(&prepared.payload, KIND_HANDLER_PREPARE_RESP).unwrap();
    assert_eq!(callbacks.load(Ordering::Relaxed), 0);
    memory.write(b"request").unwrap();
    request.clear();
    append_header(&mut request, KIND_HANDLER_REQ);
    append_string(&mut request, "source-b");
    append_string(&mut request, "topic");
    append_i64(&mut request, 0);
    append_f32(&mut request, 1.0);
    append_f32(&mut request, 1000.0);
    request.extend_from_slice(&1_000_000_000u64.to_le_bytes());
    append_lease(&mut request, &memory, 7);
    send(&mut caller, &request, None, &metrics).unwrap();
    assert!(handler.join().unwrap().unwrap_err().to_string().contains("changed source"));
    assert_eq!(callbacks.load(Ordering::Relaxed), 0);
}

#[test]
fn provider_preparation_requires_manager_proof_before_mapping() {
    const CHILD: &str = "R2KERNEL_RUST_PREPARE_AUTH_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let current = thread::current();
        let name = current.name().unwrap();
        for mode in ["required", "auto"] {
            let missing_broker = std::env::temp_dir().join(format!("r2-missing-prepare-broker-{}", std::process::id()));
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact"]).env(CHILD, "1")
                .env("R2KERNEL_RESOURCE_SERVICE_MODE", mode)
                .env("R2KERNEL_RESOURCE_SERVICE_SOCKET", missing_broker)
                .status().unwrap();
            assert!(status.success(), "manager proof failed closed incorrectly in {mode}");
        }
        return;
    }
    let metrics = super::tests::metrics();
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let callback_count = Arc::clone(&callbacks);
    let (mut caller, provider) = UnixStream::pair().unwrap();
    let provider_metrics = Arc::clone(&metrics);
    let handler = thread::spawn(move || {
        serve_connection(provider, "",
            provider_metrics, Arc::new(AtomicBool::new(false)), Arc::new(move |request| {
                callback_count.fetch_add(1, Ordering::Relaxed);
                ControlResponse { timestamp_ns: 0, status: 0, payload: request.payload }
            }))
    });
    let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
    memory.write(&[]).unwrap();
    let mut request = Vec::new();
    append_header(&mut request, KIND_HANDLER_PREPARE_REQ);
    append_string(&mut request, "source");
    append_string(&mut request, "topic");
    append_u32(&mut request, 8);
    append_u32(&mut request, 8);
    request.extend_from_slice(&100_000_000u64.to_le_bytes());
    append_lease(&mut request, &memory, 0);
    send(&mut caller, &request, Some(memory.descriptor()), &metrics).unwrap();
    assert!(handler.join().unwrap().is_err());
    assert_eq!(callbacks.load(Ordering::Relaxed), 0);
    assert_eq!(metrics.snapshot()["mapping_opens"], 0, "unverified peer mapped request memory");
    assert_eq!(metrics.snapshot()["regions_created"], 1, "unverified peer allocated a response");
}

#[test]
fn prepared_ordinary_lane_rejects_unselected_result_ready_without_sending_request() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        peer.prepare();
        assert_eq!(peer.exchange_payload(1, b"reply"), b"ordinary");
        peer.release(1, "").unwrap();
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    let error = fixture.result("target", "topic", b"unsent", 1000.0).unwrap_err();
    assert!(error.to_string().contains("did not select result-ready"));
    assert_eq!(fixture.client.transact("target", "topic", b"ordinary", 1, 1.0, 1000.0, None).unwrap().payload, b"reply");
    peer.join().unwrap();
}

#[test]
fn prepared_submillisecond_exchange_preserves_high_resolution_remaining_budget() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let (release, proceed) = mpsc::channel();
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        peer.prepare();
        // If descheduled before publication, the caller may expire without a
        // complete frame. A published request must never advertise a 1ms floor.
        if let Ok(Some(request)) = receive(&mut peer.stream, &peer.metrics) {
            require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
            let mut position = 6;
            read_string(&request.payload, &mut position).unwrap();
            read_string(&request.payload, &mut position).unwrap();
            read_u16(&request.payload, &mut position).unwrap();
            read_string(&request.payload, &mut position).unwrap();
            read_i64(&request.payload, &mut position).unwrap();
            read_f32(&request.payload, &mut position).unwrap();
            assert_eq!(read_f32(&request.payload, &mut position).unwrap(), 0.2);
            read_u32(&request.payload, &mut position).unwrap();
            read_u8(&request.payload, &mut position).unwrap();
            let remaining_ns = read_ticket(&request.payload, &mut position).unwrap();
            assert!(remaining_ns > 0 && remaining_ns <= 200_001);
        }
        proceed.recv().unwrap();
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    assert!(fixture.client.transact("target", "topic", b"request", 1, 1.0, 0.2, None).is_err());
    release.send(()).unwrap();
    peer.join().unwrap();
}
