//! Unix manager authority is established once per connection, within its cold deadline.
use super::*;
use std::net::Shutdown;

fn remaining(deadline: Instant, stop: &AtomicBool) -> ClientResult<Duration> {
    if stop.load(Ordering::Acquire) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "Control manager proof cancelled").into());
    }
    deadline.checked_duration_since(Instant::now()).filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut,
            "Control manager proof deadline expired").into())
}

fn wait(stream: &UnixStream, events: libc::c_short, deadline: Instant, stop: &AtomicBool) -> ClientResult<()> {
    loop {
        let duration = remaining(deadline, stop)?.min(Duration::from_millis(200));
        let timeout = libc::timespec { tv_sec: duration.as_secs() as libc::time_t,
            tv_nsec: duration.subsec_nanos() as libc::c_long };
        let mut descriptor = libc::pollfd { fd: stream.as_raw_fd(), events, revents: 0 };
        // SAFETY: one valid descriptor entry, a valid timeout and no signal mask.
        let result = unsafe { libc::ppoll(&mut descriptor, 1, &timeout, std::ptr::null()) };
        if result > 0 { remaining(deadline, stop)?; return Ok(()); }
        if result == 0 { continue; }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted { return Err(error.into()); }
    }
}

fn credentials(stream: &UnixStream) -> ClientResult<libc::ucred> {
    // SAFETY: a C structure of numbers, for which zero is valid.
    let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: an out structure of the given size.
    if unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED,
        (&mut peer as *mut libc::ucred).cast(), &mut size) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() || peer.pid <= 0 {
        return Err("Control manager peer credentials are unavailable".into());
    }
    Ok(peer)
}

/// Whether the peer was proven to be Control. `false` only when the operator
/// disabled the root broker; a failed proof is an error.
pub(crate) fn verify(stream: &UnixStream, deadline: Instant, stop: &AtomicBool) -> ClientResult<bool> {
    verify_with("", stream, deadline, stop)
}

/// Whether the operator requires the proof.
pub(crate) fn is_required() -> ClientResult<bool> {
    let mode = std::env::var("R2KERNEL_RESOURCE_SERVICE_MODE").unwrap_or_else(|_| "required".into());
    match mode.trim().to_ascii_lowercase().as_str() {
        "disabled" => Ok(false),
        "required" | "auto" => Ok(true),
        _ => Err("invalid R2KERNEL_RESOURCE_SERVICE_MODE".into()),
    }
}

/// Like [`verify`], with the socket of the root broker that Control named.
/// Without one, it is the configured socket.
pub(crate) fn verify_with(broker: &str, stream: &UnixStream, deadline: Instant, stop: &AtomicBool) -> ClientResult<bool> {
    remaining(deadline, stop)?;
    if !is_required()? {
        return Ok(false);
    }
    let candidate = credentials(stream)?;
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", candidate.pid))?;
    let ticks = stat.rsplit_once(')').and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .ok_or("Control manager process start ticks are unavailable")?.parse::<u64>()?;
    remaining(deadline, stop)?;
    let path = Some(broker.to_string()).filter(|path| !path.is_empty())
        .or_else(|| std::env::var("R2KERNEL_RESOURCE_SERVICE_SOCKET").ok().filter(|path| !path.is_empty()))
        .unwrap_or_else(|| "/run/r2kernel/resourced.sock".into());
    let mut broker = connect_until(&path, deadline, stop)?;
    if credentials(&broker)?.uid != 0 {
        return Err("Control manager proof requires a root-owned broker process".into());
    }
    broker.set_nonblocking(true)?;
    let request = format!("{{\"op\":\"verify_control_manager_peer\",\"pid\":{},\"process_start_ticks\":{ticks}}}\n", candidate.pid);
    let proof = exchange_json_until(&mut broker, request.as_bytes(), deadline, 8192, stop)?;
    remaining(deadline, stop)?;
    if proof["ok"] != true || proof["result"]["authorized"] != true {
        return Err("Control connection peer lacks backend manager authority".into());
    }
    Ok(true)
}

pub(super) fn exchange_json_until(
    stream: &mut UnixStream, request: &[u8], deadline: Instant, max_bytes: usize,
    stop: &AtomicBool,
) -> ClientResult<JsonValue> {
    Ok(serde_json::from_slice(&exchange_until(stream, request, deadline, max_bytes, stop)?)?)
}

/// Writes a whole request. A peer that refuses the connection closes it
/// without reading; the refusal it wrote can still be read after the failed
/// write, whose error is returned.
pub(crate) fn send_until(
    stream: &mut UnixStream, request: &[u8], deadline: Instant, stop: &AtomicBool,
) -> ClientResult<Option<std::io::Error>> {
    stream.set_nonblocking(true)?;
    let mut sent = 0;
    let mut refused = None;
    while sent < request.len() {
        remaining(deadline, stop)?;
        match stream.write(&request[sent..]) {
            Ok(0) => return Err("Control JSON peer closed during request".into()),
            Ok(count) => sent += count,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => wait(stream, libc::POLLOUT, deadline, stop)?,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {},
            Err(error) if matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) => {
                refused = Some(error);
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
    Ok(refused)
}

/// Sends the request and returns the reply bytes until the peer closes.
pub(crate) fn exchange_until(
    stream: &mut UnixStream, request: &[u8], deadline: Instant, max_bytes: usize,
    stop: &AtomicBool,
) -> ClientResult<Vec<u8>> {
    let refused = send_until(stream, request, deadline, stop)?;
    let mut response = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        remaining(deadline, stop)?;
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if response.len() + count > max_bytes { return Err("Control JSON response exceeds its limit".into()); }
                response.extend_from_slice(&buffer[..count]);
            },
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => wait(stream, libc::POLLIN, deadline, stop)?,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {},
            Err(_) if refused.is_some() => break,
            Err(error) => return Err(error.into()),
        }
    }
    if let (Some(error), true) = (refused, response.is_empty()) {
        return Err(error.into());
    }
    remaining(deadline, stop)?;
    Ok(response)
}
