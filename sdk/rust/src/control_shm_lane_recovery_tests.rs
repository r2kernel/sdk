//! Prepared-lane recovery over real Unix sockets and SHM mappings: one late or
//! peer-closed exchange fails without replay and re-prepares the same lane.
use super::result_completion_tests::{development_peer_fixture_child, Fixture, Peer};
use super::*;

fn counter(fixture: &Fixture, name: &str) -> JsonValue {
    fixture.metrics.snapshot()[name].clone()
}

fn lane(fixture: &Fixture) -> &Channel {
    &fixture.client.production_channels["target"]["topic"]
}

fn refuse_preparation(peer: &mut Peer, error: &str) {
    let request = receive(&mut peer.stream, &peer.metrics).unwrap().unwrap();
    require_header(&request.payload, KIND_PREPARE_REQ).unwrap();
    let mut response = Vec::new();
    append_header(&mut response, KIND_PREPARE_RESP);
    append_u8(&mut response, 0);
    append_string(&mut response, error);
    append_u8(&mut response, 0);
    send(&mut peer.stream, &response, None, &peer.metrics).unwrap();
    assert!(receive(&mut peer.stream, &peer.metrics).unwrap().is_none());
}

/// The new lane does not wait for the connection of the late exchange. Only a
/// Control that refuses it, as before 1.2.0, is asked again after it closed that one.
#[test]
fn a_late_lane_is_prepared_while_its_old_connection_is_open() {
    if development_peer_fixture_child() { return; }
    for refused in [false, true] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let peer = thread::spawn(move || {
            let mut first = Peer::accept(&listener, Arc::clone(&metrics));
            first.prepare();
            // The thread of this connection does not run: no answer, no close.
            let request = receive(&mut first.stream, &first.metrics).unwrap().unwrap();
            require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
            let mut second = Peer::accept(&listener, Arc::clone(&metrics));
            let open = if refused {
                refuse_preparation(&mut second, "already attached to another live caller connection");
                thread::sleep(Duration::from_millis(30));
                drop(first);
                second = Peer::accept(&listener, metrics);
                None
            } else {
                Some(first)
            };
            assert_eq!(second.prepare(), (8, 8));
            assert_eq!(second.exchange_payload(1, b"reply"), b"after");
            second.release(1, "").unwrap();
            drop(open);
        });
        fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
        assert!(fixture.client.transact("target", "topic", b"late", 1, 1.0, 10.0, None).is_err());
        assert!(lane(&fixture).failure.is_none(), "{:?}", lane(&fixture).failure);
        let next = fixture.client.transact("target", "topic", b"after", 2, 1.0, 1000.0, None);
        assert_eq!(next.unwrap().payload, b"reply");
        assert_eq!(counter(&fixture, "prepared_lane_recoveries"), 1);
        assert_eq!(counter(&fixture, "prepared_lane_recovery_failures"), 0);
        peer.join().unwrap();
    }
}

#[test]
fn late_exchange_reprepares_lane_with_its_original_contract() {
    if development_peer_fixture_child() { return; }
    for result_ready in [false, true] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let peer = thread::spawn(move || {
            let mut first = Peer::accept(&listener, Arc::clone(&metrics));
            assert_eq!(first.prepare(), (16, 24));
            assert_eq!(first.exchange_payload(1, b"reply-1"), b"request-1");
            first.release(1, "").unwrap();
            // Control finishes the late transaction after the caller's deadline.
            assert_eq!(first.answer_payload(2, b"late", Duration::from_millis(60)), b"request-2");
            assert!(receive(&mut first.stream, &first.metrics).unwrap().is_none(),
                "a late request must be followed by a half-close, never a replay");
            drop(first);
            let mut second = Peer::accept(&listener, metrics);
            assert_eq!(second.prepare(), (16, 24), "re-preparation changed the declared capacities");
            assert_eq!(second.exchange_payload(1, b"reply-3"), b"request-3");
            second.release(1, "").unwrap();
        });
        fixture.client.prepare_control("target", "topic", 16, 24, 1000, result_ready).unwrap();
        let first = fixture.client.transact("target", "topic", b"request-1", 1, 1.0, 1000.0, None).unwrap();
        assert_eq!(first.payload, b"reply-1");
        let started = Instant::now();
        let error = fixture.client.transact("target", "topic", b"request-2", 2, 1.0, 10.0, None).unwrap_err();
        assert!(error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
            "the late exchange must still fail: {error}");
        assert!(started.elapsed() < Duration::from_millis(1000), "recovery exceeded the preparation timeout");
        assert!(lane(&fixture).failure.is_none() && lane(&fixture).prepared,
            "the late exchange left the lane invalidated: {:?}", lane(&fixture).failure);
        assert_eq!(lane(&fixture).result_ready, result_ready);
        assert_eq!(counter(&fixture, "prepared_lane_recoveries"), 1);
        assert_eq!(counter(&fixture, "prepared_lane_recovery_failures"), 0);
        let recovered = if result_ready {
            fixture.client.transact_result_ready("target", "topic", b"request-3", 3, 1.0, 1000.0, None)
        } else {
            fixture.client.transact("target", "topic", b"request-3", 3, 1.0, 1000.0, None)
        };
        assert_eq!(recovered.unwrap().payload, b"reply-3");
        if result_ready {
            fixture.client.wait_control_reclaimed("target", "topic", 1000).unwrap();
        }
        peer.join().unwrap();
    }
}

#[test]
fn peer_closed_exchange_reprepares_lane() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let peer = thread::spawn(move || {
        let mut first = Peer::accept(&listener, Arc::clone(&metrics));
        first.prepare();
        let request = receive(&mut first.stream, &first.metrics).unwrap().unwrap();
        require_header(&request.payload, KIND_TRANSACT_REQ).unwrap();
        drop(first); // Control closed the lane without a reply.
        let mut second = Peer::accept(&listener, metrics);
        assert_eq!(second.prepare(), (8, 8));
        assert_eq!(second.exchange_payload(1, b"reply"), b"after");
        second.release(1, "").unwrap();
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    let error = fixture.client.transact("target", "topic", b"lost", 1, 1.0, 1000.0, None).unwrap_err();
    assert!(error.to_string().contains("peer closed before reply"), "{error}");
    let next = fixture.client.transact("target", "topic", b"after", 2, 1.0, 1000.0, None);
    assert_eq!(next.unwrap().payload, b"reply");
    assert_eq!(counter(&fixture, "prepared_lane_recoveries"), 1);
    peer.join().unwrap();
}

/// Control closed or reset the lane while the caller used it. A
/// send that fails with EPIPE, or a receive that fails with ECONNRESET, is
/// peer-closed: the exchange fails without replay and the lane is re-prepared.
#[test]
fn reset_or_broken_pipe_exchange_reprepares_lane() {
    if development_peer_fixture_child() { return; }
    for unread in [true, false] {
        let mut fixture = Fixture::new();
        let listener = fixture.listener.try_clone().unwrap();
        let metrics = Arc::clone(&fixture.metrics);
        let (dropped_sender, dropped) = std::sync::mpsc::channel();
        let peer = thread::spawn(move || {
            let mut first = Peer::accept(&listener, Arc::clone(&metrics));
            first.prepare();
            if unread {
                // Close with the request unread: the caller's receive gets ECONNRESET.
                let mut readable = libc::pollfd { fd: first.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd that lives until the call returns.
                assert_eq!(unsafe { libc::poll(&mut readable, 1, 5000) }, 1);
            }
            drop(first); // Without unread data the caller's next send gets EPIPE.
            dropped_sender.send(()).unwrap();
            let mut second = Peer::accept(&listener, metrics);
            assert_eq!(second.prepare(), (8, 8));
            assert_eq!(second.exchange_payload(1, b"reply"), b"after");
            second.release(1, "").unwrap();
        });
        fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
        if !unread {
            dropped.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let error = fixture.client.transact("target", "topic", b"lost", 1, 1.0, 1000.0, None).unwrap_err();
        let kind = error.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
        let expected = if unread { std::io::ErrorKind::ConnectionReset } else { std::io::ErrorKind::BrokenPipe };
        assert_eq!(kind, Some(expected), "{error}");
        assert!(lane(&fixture).failure.is_none() && lane(&fixture).prepared,
            "the reset left the lane invalidated: {:?}", lane(&fixture).failure);
        let next = fixture.client.transact("target", "topic", b"after", 2, 1.0, 1000.0, None);
        assert_eq!(next.unwrap().payload, b"reply");
        assert_eq!(counter(&fixture, "prepared_lane_recoveries"), 1);
        peer.join().unwrap();
    }
}

#[test]
fn failed_re_preparation_keeps_the_tombstone() {
    if development_peer_fixture_child() { return; }
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let peer = thread::spawn(move || {
        let mut first = Peer::accept(&listener, Arc::clone(&metrics));
        first.prepare();
        first.answer_payload(1, b"late", Duration::from_millis(60));
        assert!(receive(&mut first.stream, &first.metrics).unwrap().is_none());
        drop(first);
        // The old connection was open at the first attempt, so there is a second one, not more.
        for _ in 0..2 {
            refuse_preparation(&mut Peer::accept(&listener, Arc::clone(&metrics)), "provider unavailable");
        }
    });
    fixture.client.prepare_control("target", "topic", 8, 8, 1000, false).unwrap();
    assert!(fixture.client.transact("target", "topic", b"late", 1, 1.0, 10.0, None).is_err());
    peer.join().unwrap();
    assert_eq!(counter(&fixture, "prepared_lane_recoveries"), 0);
    assert_eq!(counter(&fixture, "prepared_lane_recovery_failures"), 1);
    let opened = counter(&fixture, "channels_opened");
    let started = Instant::now();
    // The tombstone fails explicitly: no cold setup, no reconnect, no request.
    let error = fixture.client.transact("target", "topic", b"never sent", 2, 1.0, 1000.0, None)
        .unwrap_err().to_string();
    assert!(started.elapsed() < Duration::from_millis(100));
    assert!(error.contains("reprepare or explicitly rebind"), "{error}");
    assert!(error.contains("re-preparation failed: Control preparation failed: provider unavailable"), "{error}");
    assert_eq!(counter(&fixture, "channels_opened"), opened);
    assert_eq!(counter(&fixture, "active_channels"), 0, "the tombstone must not hold lane resources");
    fixture.client.connect("target", "127.0.0.1", 1234).unwrap();
    assert!(!fixture.client.production_channels.contains_key("target"), "rebind clears the tombstone");
}

#[test]
fn unpublished_deadline_keeps_lane() {
    if development_peer_fixture_child() { return; }
    // A large request makes the SHM write long enough for the deadline to
    // expire after the request was written but before it was published.
    const CAPACITY: usize = 1024 * 1024;
    let mut fixture = Fixture::new();
    let listener = fixture.listener.try_clone().unwrap();
    let metrics = Arc::clone(&fixture.metrics);
    let peer = thread::spawn(move || {
        let mut peer = Peer::accept(&listener, metrics);
        assert_eq!(peer.prepare(), (CAPACITY, 8));
        assert_eq!(peer.exchange_payload(1, b"reply"), b"after");
        peer.release(1, "").unwrap();
    });
    fixture.client.prepare_control("target", "topic", CAPACITY, 8, 1000, false).unwrap();
    let large = vec![7u8; CAPACITY];
    let before = fixture.metrics.snapshot();
    let mut unpublished = None;
    for deadline_us in [1u32, 2, 4, 8, 16].iter().cycle().take(500) {
        let error = fixture.client.transact("target", "topic", &large, 1, 1.0, *deadline_us as f32 / 1000.0, None)
            .unwrap_err().to_string();
        if error.contains("reclamation barrier timed out") {
            continue; // Expired before the lane was acquired; nothing to observe.
        }
        assert!(error.contains("before request SHM write") || error.contains("before publication"), "{error}");
        unpublished = Some(error);
        break;
    }
    assert!(unpublished.is_some(), "no deadline expired between lane acquisition and publication");
    assert!(lane(&fixture).failure.is_none(), "an unpublished deadline invalidated the lane");
    let next = fixture.client.transact("target", "topic", b"after", 2, 1.0, 1000.0, None).unwrap();
    assert_eq!(next.payload, b"reply");
    peer.join().unwrap();
    let after = fixture.metrics.snapshot();
    for field in ["channels_opened", "mapping_opens", "regions_created"] {
        assert_eq!(before[field], after[field], "an unpublished deadline changed {field}");
    }
    assert_eq!(after["prepared_lane_recoveries"], 0);
}
