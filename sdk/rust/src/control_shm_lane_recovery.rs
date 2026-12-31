//! Cold failure handling of a Control v5 lane after a failed transaction.
//!
//! The failed exchange is never replayed and its error is always returned.
//! - A deadline that expired before anything reached Control keeps the
//!   prepared lane: only that exchange failed.
//! - A published exchange that went late, or whose connection Control closed
//!   (end of stream before a frame, or a send or receive that failed with
//!   EPIPE or ECONNRESET), half-closes the lane and prepares it again at once
//!   with its original capacities, completion mode and timeout, which bounds
//!   the whole recovery. Control gives the lane of a closed caller to its next
//!   connection. A Control before 1.2.0 refuses that until it closed the failed
//!   connection; the recovery then waits for that and prepares once more. A
//!   failed re-preparation leaves the explicit tombstone in place.
//! - Every other failure tombstones a prepared lane and discards an ordinary one.
use super::*;
use std::net::Shutdown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    /// The exchange deadline expired before publication.
    Unpublished,
    /// A published exchange missed its deadline, or Control closed or reset the lane.
    LateOrPeerClosed,
    /// Protocol, capacity, route, codec or socket failure.
    Other,
}

fn classify(error: &(dyn std::error::Error + 'static)) -> FailureKind {
    if error.is::<PeerClosed>() {
        return FailureKind::LateOrPeerClosed;
    }
    match error.downcast_ref::<std::io::Error>() {
        Some(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            if io.get_ref().is_some_and(|inner| inner.is::<UnpublishedDeadline>()) {
                FailureKind::Unpublished
            } else {
                FailureKind::LateOrPeerClosed
            }
        }
        // The lane socket's send found Control's end closed, or its receive
        // found it reset: Control closed the lane as with end of stream.
        Some(io) if matches!(io.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => {
            FailureKind::LateOrPeerClosed
        }
        _ => FailureKind::Other,
    }
}

/// Cold: settle the lane of a failed transaction (see the module comment).
#[cold]
#[inline(never)]
pub(super) fn fail_lane(
    client: &mut ManagedControlClient, target: &str, topic: &str,
    error: &(dyn std::error::Error + 'static), metrics: &Metrics,
) {
    metrics.record_error(error);
    let kind = classify(error);
    let mut recover = false;
    if let Some(lanes) = client.production_channels.get_mut(target) {
        if let Some(channel) = lanes.get_mut(topic).filter(|channel| channel.prepared) {
            if kind == FailureKind::Unpublished {
                // Nothing reached Control, so the prepared lane, its mappings
                // and its ticket sequence stay synchronized.
                return;
            }
            channel.failure = Some(format!("prepared Control lane invalidated; reprepare or explicitly rebind: {error}"));
            recover = kind == FailureKind::LateOrPeerClosed && channel.preparation.is_some();
            if let Ok(io) = channel.io_mut() {
                // A recoverable lane keeps its read side so it can observe
                // Control finishing the failed transaction and closing.
                let _ = io.stream.shutdown(if recover { Shutdown::Write } else { Shutdown::Both });
            } else {
                recover = false;
            }
        } else {
            lanes.remove(topic);
        }
    }
    if !recover && client.production_channels.get(target).is_some_and(BTreeMap::is_empty) {
        client.production_channels.remove(target);
    }
    client.routes.remove(target);
    if recover {
        recover_prepared_lane(client, target, topic, metrics);
    }
}

/// Cold: one bounded re-preparation of the failed prepared lane.
fn recover_prepared_lane(client: &mut ManagedControlClient, target: &str, topic: &str, metrics: &Metrics) {
    let mut failed = client.production_channels.get_mut(target).and_then(|lanes| lanes.remove(topic))
        .expect("recoverable prepared Control lane");
    let contract = failed.preparation.expect("prepared Control lane contract");
    let deadline = Instant::now() + Duration::from_millis(contract.timeout_ms as u64);
    let (result_ready, route) = (failed.result_ready, failed.route.clone());
    let wire_topic = std::mem::take(&mut failed.wire_topic);
    let failure = failed.failure.take().expect("failed prepared Control lane");
    let retired = failed.retire_socket();
    // Releases the failed lane's memory budget and release worker before its
    // replacement is allocated.
    drop(failed);
    let closed = peer_closed_by(retired.as_ref(), Instant::now());
    client.routes.insert(target.to_owned(), route.clone());
    let mut result = prepare_until(client, target, topic, contract, result_ready, deadline);
    if result.is_err() && !closed && peer_closed_by(retired.as_ref(), deadline) {
        result = prepare_until(client, target, topic, contract, result_ready, deadline);
    }
    match result {
        Ok(()) => metrics.update(|counts| counts.prepared_lane_recoveries += 1),
        Err(error) => {
            metrics.update(|counts| counts.prepared_lane_recovery_failures += 1);
            client.routes.remove(target);
            client.production_channels.entry(target.to_owned()).or_default().insert(topic.to_owned(),
                Channel::tombstone(result_ready, wire_topic, route,
                    format!("{failure}; prepared lane re-preparation failed: {error}")));
        }
    }
}

/// Discard late frames (their descriptors are closed with the data) and tell
/// whether Control closed the half-closed lane by the deadline.
fn peer_closed_by(retired: Option<&UnixStream>, deadline: Instant) -> bool {
    let Some(stream) = retired else { return true };
    let mut discarded = [0u8; 256];
    loop {
        // SAFETY: a writable buffer of the given length.
        let count = unsafe {
            libc::recv(stream.as_raw_fd(), discarded.as_mut_ptr().cast(), discarded.len(), libc::MSG_DONTWAIT)
        };
        if count == 0 {
            return true;
        }
        if count > 0 {
            continue;
        }
        match std::io::Error::last_os_error().kind() {
            std::io::ErrorKind::Interrupted => continue,
            std::io::ErrorKind::ConnectionReset => return true,
            std::io::ErrorKind::WouldBlock => {}
            _ => return false,
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let mut descriptor = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let wait_ms = remaining.as_millis().clamp(1, 1000) as libc::c_int;
        // SAFETY: one valid descriptor entry.
        if unsafe { libc::poll(&mut descriptor, 1, wait_ms) } < 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return false;
        }
    }
}
