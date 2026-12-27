//! One request to the resource broker: a line of JSON each way, and one
//! descriptor with the reply.
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use super::{Brokered, ResourceBrokerClient};
use crate::control_frame::{connect_until, receive_wait, send_all};
use crate::error::{Error, Result};

/// For the whole request, unless it has a time of its own.
pub(super) const TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REPLY_BYTES: usize = 1024 * 1024;

fn invalid(text: impl Into<String>) -> Error {
    Error::Runtime(text.into())
}

/// Nothing is repeated: after a failed receive the broker may have done it.
pub(super) fn send(client: &ResourceBrokerClient, op: &str, mut request: JsonValue, timeout: Duration) -> Result<Brokered<OwnedFd>> {
    request["op"] = op.into();
    request["lease_id"] = client.lease_id.as_str().into();
    let mut line = request.to_string().into_bytes();
    line.push(b'\n');

    let (deadline, running) = (Instant::now() + timeout, AtomicBool::new(false));
    let failed = |error: io::Error| match error.kind() {
        io::ErrorKind::TimedOut => Error::Timeout("R2Kernel resource request deadline exceeded".into()),
        io::ErrorKind::InvalidData => invalid("Invalid R2Kernel resource response ancillary descriptors"),
        _ => invalid(format!("R2Kernel resource request to {} failed: {error}", client.socket_path.display())),
    };
    let path = client.socket_path.to_str().ok_or_else(|| Error::Config("the path of the resource broker is not UTF-8".into()))?;
    let stream = connect_until(path, deadline, &running).map_err(failed)?;
    send_all(&stream, &line, deadline, &running).map_err(failed)?;

    // Every descriptor that arrives is in this list, which closes them.
    let mut descriptors = Vec::new();
    let mut reply = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = receive_wait(&stream, &mut buffer, &mut descriptors, deadline, &running).map_err(failed)?;
        if descriptors.len() > 1 {
            return Err(invalid("Invalid R2Kernel resource response ancillary descriptors"));
        }
        if count == 0 {
            return Err(invalid("R2Kernel resource response ended before a complete line"));
        }
        let received = &buffer[..count];
        reply.extend_from_slice(received);
        if reply.len() > MAX_REPLY_BYTES {
            return Err(invalid("R2Kernel resource response exceeds 1 MiB"));
        }
        match received.iter().position(|byte| *byte == b'\n') {
            None => {}
            Some(end) if end + 1 == count => break,
            Some(_) => return Err(invalid("R2Kernel resource connection permits exactly one response")),
        }
    }
    let mut reply: JsonValue = serde_json::from_slice(&reply)
        .map_err(|error| invalid(format!("Malformed R2Kernel resource response: {error}")))?;
    match reply["ok"].as_bool() {
        Some(true) => {}
        Some(false) => {
            let text = |key: &str| reply[key].as_str().filter(|text| !text.is_empty());
            return Err(Error::refused(text("error_code").unwrap_or(""), text("error").unwrap_or("R2Kernel resource request failed")));
        }
        None => return Err(invalid("Malformed R2Kernel resource response")),
    }
    let JsonValue::Object(metadata) = reply["result"].take() else {
        return Err(invalid("Malformed R2Kernel resource response result"));
    };
    let handle = descriptors.pop().ok_or_else(|| invalid("R2Kernel resource response did not include a file descriptor"))?;
    if Instant::now() >= deadline {
        return Err(failed(io::ErrorKind::TimedOut.into()));
    }
    Ok(Brokered { handle, metadata })
}

/// A number that the kernel knows about a socket.
pub(super) fn socket_option(socket: &impl AsRawFd, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `value` and `size` are writable and of the stated size.
    let result = unsafe {
        libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, option, (&raw mut value).cast(), &mut size)
    };
    if result == 0 { Ok(value) } else { Err(io::Error::last_os_error()) }
}

pub(super) fn is_unix_stream(socket: &OwnedFd, is_listening: bool) -> bool {
    [(libc::SO_DOMAIN, libc::AF_UNIX), (libc::SO_TYPE, libc::SOCK_STREAM), (libc::SO_ACCEPTCONN, is_listening.into())]
        .into_iter().all(|(option, expected)| socket_option(socket, option).is_ok_and(|value| value == expected))
}
