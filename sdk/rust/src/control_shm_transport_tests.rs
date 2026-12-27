use super::*;
use crate::control_shm_memory::Limits;
use std::os::fd::AsFd;

pub(super) fn metrics() -> Arc<Metrics> {
    Metrics::new(Limits {
        min_region_bytes: 4096,
        max_region_bytes: 2 * 1024 * 1024,
        max_channels: 8,
        max_owned_bytes: 16 * 1024 * 1024,
        max_mapped_bytes: 16 * 1024 * 1024,
    })
}

#[test]
fn production_provider_rejects_v4_before_mapping_or_callback() {
    for kind in [KIND_HANDLER_PREPARE_REQ, KIND_HANDLER_REQ] {
        let metrics = metrics();
        let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_count = Arc::clone(&callbacks);
        let (mut caller, provider) = UnixStream::pair().unwrap();
        let provider_metrics = Arc::clone(&metrics);
        let provider_thread = thread::spawn(move || {
            serve_connection(provider, "", provider_metrics,
                Arc::new(AtomicBool::new(false)), Arc::new(move |request| {
                    callback_count.fetch_add(1, Ordering::Relaxed);
                    ControlResponse { timestamp_ns: 0, status: 0, payload: request.payload }
                }))
        });
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        memory.write(b"request").unwrap();
        let mut frame = Vec::new();
        append_header(&mut frame, kind);
        frame[4] = 4;
        append_string(&mut frame, "component.test");
        append_string(&mut frame, "test-control");
        if kind == KIND_HANDLER_PREPARE_REQ {
            append_u32(&mut frame, 8);
            append_u32(&mut frame, 8);
        } else {
            append_i64(&mut frame, 123);
            append_f32(&mut frame, 1.0);
            append_f32(&mut frame, 1000.0);
        }
        append_ticket(&mut frame, 1_000_000_000);
        append_lease(&mut frame, &memory, if kind == KIND_HANDLER_PREPARE_REQ { 0 } else { 7 });
        send(&mut caller, &frame, Some(memory.descriptor()), &metrics).unwrap();
        let error = provider_thread.join().unwrap().unwrap_err();
        assert!(error.to_string().contains("incompatible Control v5 frame"));
        assert_eq!(callbacks.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.snapshot()["mapping_opens"], 0);
        assert_eq!(metrics.snapshot()["payload_reads"], 0);
    }
}

#[test]
fn production_handler_uses_persistent_fd_regions_in_both_directions() {
    if result_completion_tests::development_peer_fixture_child() { return; }
    let metrics = metrics();
    let (mut caller, provider) = UnixStream::pair().unwrap();
    caller
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let provider_metrics = Arc::clone(&metrics);
    let stop = Arc::new(AtomicBool::new(false));
    let provider_thread = thread::spawn(move || {
        serve_connection(
            provider,
            "",
            provider_metrics,
            stop,
            Arc::new(|request| ControlResponse {
                timestamp_ns: request.timestamp_ns,
                status: 7,
                payload: request.payload,
            }),
        )
        .unwrap();
    });
    {
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics)).unwrap();
        for size in [0, 64, 64, 65536, 1024 * 1024, 64] {
            let payload = vec![size as u8; size];
            let changed = memory.write(&payload).unwrap();
            let mut frame = Vec::new();
            append_header(&mut frame, KIND_HANDLER_REQ);
            append_string(&mut frame, "component.test");
            append_string(&mut frame, "test-control");
            append_i64(&mut frame, 123);
            append_f32(&mut frame, 1.0);
            append_f32(&mut frame, 1000.0);
            frame.extend_from_slice(&1_000_000_000u64.to_le_bytes());
            append_lease(&mut frame, &memory, payload.len());
            send(
                &mut caller,
                &frame,
                changed.then(|| memory.descriptor()),
                &metrics,
            )
            .unwrap();
            let response = receive(&mut caller, &metrics).unwrap().unwrap();
            require_header(&response.payload, KIND_HANDLER_RESP).unwrap();
            let mut position = 6;
            assert_eq!(read_u16(&response.payload, &mut position).unwrap(), 7);
            assert_eq!(read_i64(&response.payload, &mut position).unwrap(), 123);
            assert_eq!(
                read_lease(
                    &response.payload,
                    &mut position,
                    response.descriptor,
                    &mut memory
                )
                .unwrap(),
                payload
            );
        }
    }
    drop(caller); // idle EOF is normal, not an error/reconnect loop
    provider_thread.join().unwrap();
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot["active_channels"], 0);
    assert_eq!(snapshot["owned_bytes"], 0);
    assert_eq!(snapshot["mapped_bytes"], 0);
    assert_eq!(snapshot["fd_sent"], snapshot["fd_received"]);
    assert_eq!(snapshot["payload_reads"], 12);
    assert_eq!(snapshot["payload_writes"], 12);
    assert_eq!(snapshot["io_errors"], 0);
}

fn exercise_response_acknowledgement(fault: &'static str) {
    let metrics = metrics();
    let (mut caller, mut peer) = UnixStream::pair().unwrap();
    let peer_thread = thread::spawn(move || {
        let stop = AtomicBool::new(false);
        let acknowledgement = read_frame(&peer, Instant::now() + Duration::from_secs(1),
            &stop,
        )
        .unwrap()
        .unwrap();
        assert!(acknowledgement.descriptor.is_none());
        require_header(&acknowledgement.payload, KIND_RESPONSE_CONSUMED).unwrap();
        let mut position = 6;
        assert_eq!(read_ticket(&acknowledgement.payload, &mut position).unwrap(), 1);
        assert_eq!(
            read_lease_fields(&acknowledgement.payload, &mut position).unwrap(),
            Lease {
                token: "response-region".to_owned(),
                index: 0,
                capacity: 4096,
                count: 1,
                length: 0,
            }
        );
        assert_eq!(position, acknowledgement.payload.len());

        if fault == "missing" {
            return;
        }
        let released_ticket = if fault == "wrong_ticket" { 2 } else { 1 };
        let mut released = Vec::new();
        append_header(&mut released, KIND_RESPONSE_RELEASED);
        append_ticket(&mut released, released_ticket);
        if fault == "trailing" {
            released.push(0);
        }
        if fault == "partial_deadline" {
            peer.write_all(&(released.len() as u32).to_le_bytes()).unwrap();
            peer.write_all(&released[..7]).unwrap();
            thread::sleep(Duration::from_millis(120));
            let _ = peer.write_all(&released[7..]);
            return;
        }
        if fault == "descriptor" {
            let (descriptor_holder, _other_end) = UnixStream::pair().unwrap();
            write_frame(&peer, &released, Some(descriptor_holder.as_fd()), Instant::now() + Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap();
        } else {
            write_frame(&peer, &released, None, Instant::now() + Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap();
        }
    });

    let lease = Lease {
        token: "response-region".to_owned(),
        index: 0,
        capacity: 4096,
        count: 1,
        length: 0,
    };
    let deadline = Instant::now()
        + if fault == "partial_deadline" {
            Duration::from_millis(40)
        } else {
            Duration::from_millis(500)
        };
    let result = acknowledge_response(
        &mut caller,
        &metrics,
        1,
        1,
        &lease,
        deadline,
        &AtomicBool::new(false),
    );
    peer_thread.join().unwrap();
    assert_eq!(result.is_ok(), fault == "valid", "fault case: {fault}");
}

#[test]
fn caller_response_acknowledgement_rejects_bad_missing_and_delayed_release() {
    for fault in [
        "valid",
        "wrong_ticket",
        "trailing",
        "descriptor",
        "missing",
        "partial_deadline",
    ] {
        exercise_response_acknowledgement(fault);
    }
}
