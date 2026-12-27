//! Frames of the local Control protocol on a Unix stream socket.
//!
//! A frame is a little-endian 32-bit length and that many bytes. A descriptor
//! of a shared-memory region may travel with the first byte of the length and
//! nowhere else. All waits end at an absolute deadline or when `stop` is set.
use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::locked_memory::LockPermit;

pub(crate) const MAX_FRAME_BYTES: usize = 64 * 1024;
const MIN_FRAME_BYTES: usize = 6;
const PREFIX_BYTES: usize = 4;
/// Room for more descriptors than allowed, so extra ones are seen and closed.
const DESCRIPTOR_SLOTS: usize = 16;
const ANCILLARY_BYTES: usize = 256;
/// Longest wait between two looks at `stop`.
const STOP_INTERVAL: Duration = Duration::from_millis(100);

#[repr(C, align(8))]
struct Ancillary([u8; ANCILLARY_BYTES]);

/// A received frame whose bytes stay in the reused buffer.
pub(crate) struct FrameView<'a> {
    pub payload: &'a [u8],
    pub descriptor: Option<OwnedFd>,
}

/// A received frame with its own bytes.
#[derive(Debug)]
pub(crate) struct Frame {
    pub payload: Vec<u8>,
    pub descriptor: Option<OwnedFd>,
}

/// Receive storage of one connection, allocated once.
pub(crate) struct FrameBuffer {
    bytes: Vec<u8>,
    /// Present when the memory is locked.
    locked: Option<LockPermit>,
}

impl FrameBuffer {
    /// `locked` keeps the storage in memory, for a prepared lane.
    pub fn new(capacity: usize, locked: bool) -> io::Result<Self> {
        if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&capacity) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid local Control frame capacity"));
        }
        let bytes = vec![0; capacity];
        let permit = locked.then(|| LockPermit::new(capacity)).transpose()?;
        if locked {
            // SAFETY: exactly the range of this allocation, which is never resized.
            if unsafe { libc::mlock(bytes.as_ptr().cast(), bytes.len()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { bytes, locked: permit })
    }
}

impl Drop for FrameBuffer {
    fn drop(&mut self) {
        if self.locked.is_some() {
            // SAFETY: the range locked in `new`.
            unsafe { libc::munlock(self.bytes.as_ptr().cast(), self.bytes.len()) };
        }
    }
}

fn protocol(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn check_attempt(deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "local Control I/O was stopped"));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "local Control I/O deadline expired"));
    }
    Ok(())
}

/// Waits until the socket is ready, at most until `deadline`.
fn wait_ready(socket: libc::c_int, events: libc::c_short, deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    loop {
        check_attempt(deadline, stop)?;
        let wait = deadline.saturating_duration_since(Instant::now()).min(STOP_INTERVAL);
        let timeout = libc::timespec { tv_sec: wait.as_secs() as libc::time_t, tv_nsec: wait.subsec_nanos() as libc::c_long };
        let mut descriptor = libc::pollfd { fd: socket, events, revents: 0 };
        // SAFETY: one valid pollfd, a valid timeout and no signal mask.
        let ready = unsafe { poll_until(&mut descriptor, &timeout) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

#[cfg(target_os = "linux")]
unsafe fn poll_until(descriptor: &mut libc::pollfd, timeout: &libc::timespec) -> libc::c_int {
    libc::ppoll(descriptor, 1, timeout, std::ptr::null())
}

#[cfg(not(target_os = "linux"))]
unsafe fn poll_until(descriptor: &mut libc::pollfd, timeout: &libc::timespec) -> libc::c_int {
    let milliseconds = timeout.tv_sec as i64 * 1000 + (timeout.tv_nsec as i64 + 999_999) / 1_000_000;
    libc::poll(descriptor, 1, milliseconds as libc::c_int)
}

/// Connects to a Unix socket, with a bounded wait for a full backlog.
pub(crate) fn connect_until(endpoint: &str, deadline: Instant, stop: &AtomicBool) -> io::Result<UnixStream> {
    // SAFETY: an all-zero sockaddr_un is valid.
    let mut address: libc::sockaddr_un = unsafe { zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = endpoint.as_bytes();
    if path.is_empty() || path.len() >= address.sun_path.len() || path.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid local Control socket path"));
    }
    for (target, byte) in address.sun_path.iter_mut().zip(path) {
        *target = *byte as libc::c_char;
    }
    #[cfg(target_os = "linux")]
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    #[cfg(not(target_os = "linux"))]
    let kind = libc::SOCK_STREAM;
    // SAFETY: plain values; the result is checked before it is owned.
    let socket = unsafe { libc::socket(libc::AF_UNIX, kind, 0) };
    if socket < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(socket) });
    stream.set_nonblocking(true)?;
    loop {
        check_attempt(deadline, stop)?;
        // SAFETY: a valid address of the passed length.
        let status = unsafe {
            libc::connect(socket, (&raw const address).cast(), size_of::<libc::sockaddr_un>() as libc::socklen_t)
        };
        if status == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EISCONN) => break,
            Some(libc::EINPROGRESS) => {
                wait_ready(socket, libc::POLLOUT, deadline, stop)?;
                if let Some(error) = stream.take_error()? {
                    return Err(error);
                }
                break;
            }
            // A Unix listener with a full backlog reports EAGAIN and cannot be polled for.
            Some(libc::EAGAIN) => std::thread::sleep(Duration::from_millis(1)),
            _ => return Err(error),
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Sends one frame, with `descriptor` attached to its first byte.
pub(crate) fn write_frame(
    stream: &UnixStream, payload: &[u8], descriptor: Option<BorrowedFd<'_>>, deadline: Instant, stop: &AtomicBool,
) -> io::Result<()> {
    if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&payload.len()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "local Control frame size is invalid"));
    }
    let prefix = (payload.len() as u32).to_le_bytes();
    let total = PREFIX_BYTES + payload.len();
    let mut sent = 0;
    while sent < total {
        check_attempt(deadline, stop)?;
        let (head, body) = if sent < PREFIX_BYTES { (&prefix[sent..], payload) } else { (&[][..], &payload[sent - PREFIX_BYTES..]) };
        match send_once(stream, head, body, descriptor.filter(|_| sent == 0)) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "local Control socket closed while sending a frame")),
            Ok(count) => sent += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait_ready(stream.as_raw_fd(), libc::POLLOUT, deadline, stop)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn send_once(stream: &UnixStream, head: &[u8], body: &[u8], descriptor: Option<BorrowedFd<'_>>) -> io::Result<usize> {
    let mut parts = [
        libc::iovec { iov_base: head.as_ptr().cast_mut().cast(), iov_len: head.len() },
        libc::iovec { iov_base: body.as_ptr().cast_mut().cast(), iov_len: body.len() },
    ];
    let mut ancillary = Ancillary([0; ANCILLARY_BYTES]);
    // SAFETY: an all-zero msghdr is valid.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = parts.as_mut_ptr();
    message.msg_iovlen = parts.len() as _;
    if let Some(descriptor) = descriptor {
        let size = size_of::<libc::c_int>() as libc::c_uint;
        message.msg_control = ancillary.0.as_mut_ptr().cast();
        // SAFETY: the control buffer is aligned and larger than one descriptor header.
        unsafe {
            message.msg_controllen = libc::CMSG_SPACE(size) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size) as _;
            libc::CMSG_DATA(header).cast::<libc::c_int>().write_unaligned(descriptor.as_raw_fd());
        }
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    // SAFETY: `message` points to storage that lives through the call.
    let count = unsafe { libc::sendmsg(stream.as_raw_fd(), &message, flags) };
    if count < 0 { Err(io::Error::last_os_error()) } else { Ok(count as usize) }
}

/// One `recvmsg`. Every received descriptor is owned before anything is checked.
fn receive_once(stream: &UnixStream, output: &mut [u8], descriptors: &mut Vec<OwnedFd>) -> io::Result<usize> {
    let mut part = libc::iovec { iov_base: output.as_mut_ptr().cast(), iov_len: output.len() };
    let mut ancillary = Ancillary([0; ANCILLARY_BYTES]);
    // SAFETY: an all-zero msghdr is valid.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &mut part;
    message.msg_iovlen = 1;
    message.msg_control = ancillary.0.as_mut_ptr().cast();
    // SAFETY: a constant computation.
    let control = unsafe { libc::CMSG_SPACE((size_of::<libc::c_int>() * DESCRIPTOR_SLOTS) as libc::c_uint) } as usize;
    debug_assert!(control <= ANCILLARY_BYTES);
    message.msg_controllen = control as _;
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::MSG_DONTWAIT;
    // SAFETY: `message` points to storage that lives through the call.
    let count = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, flags) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut malformed = message.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0;
    // SAFETY: the kernel filled the control buffer; the macros stay inside it.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            let bytes = ((*header).cmsg_len as usize).saturating_sub(libc::CMSG_LEN(0) as usize);
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                malformed |= bytes % size_of::<libc::c_int>() != 0;
                for index in 0..bytes / size_of::<libc::c_int>() {
                    let descriptor = libc::CMSG_DATA(header).cast::<libc::c_int>().add(index).read_unaligned();
                    descriptors.push(OwnedFd::from_raw_fd(descriptor));
                }
            } else {
                malformed = true;
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if malformed {
        return Err(protocol("local Control frame has malformed ancillary data"));
    }
    Ok(count as usize)
}

/// Sends bytes that are no frame.
pub(crate) fn send_all(stream: &UnixStream, mut bytes: &[u8], deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    while !bytes.is_empty() {
        check_attempt(deadline, stop)?;
        match send_once(stream, bytes, &[], None) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait_ready(stream.as_raw_fd(), libc::POLLOUT, deadline, stop)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Receives some bytes and the descriptors that came with them; no bytes mean
/// that the peer closed. The descriptors are owned even after an error.
pub(crate) fn receive_wait(
    stream: &UnixStream, output: &mut [u8], descriptors: &mut Vec<OwnedFd>, deadline: Instant, stop: &AtomicBool,
) -> io::Result<usize> {
    loop {
        check_attempt(deadline, stop)?;
        match receive_once(stream, output, descriptors) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait_ready(stream.as_raw_fd(), libc::POLLIN, deadline, stop)?,
            result => return result,
        }
    }
}

/// Fills `output`; a descriptor or the end of the stream in the middle is an error.
fn receive_rest(stream: &UnixStream, mut output: &mut [u8], deadline: Instant, stop: &AtomicBool) -> io::Result<()> {
    let mut unexpected = Vec::new();
    while !output.is_empty() {
        let count = receive_wait(stream, output, &mut unexpected, deadline, stop)?;
        if !unexpected.is_empty() {
            return Err(protocol("local Control descriptor arrived inside a frame"));
        }
        if count == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "local Control socket closed inside a frame"));
        }
        output = &mut output[count..];
    }
    Ok(())
}

/// Receives one frame into `buffer`. `None` means the peer closed cleanly.
pub(crate) fn read_frame_into<'a>(
    stream: &UnixStream, buffer: &'a mut FrameBuffer, deadline: Instant, stop: &AtomicBool,
) -> io::Result<Option<FrameView<'a>>> {
    let mut prefix = [0; PREFIX_BYTES];
    let mut descriptors = Vec::new();
    let count = receive_wait(stream, &mut prefix, &mut descriptors, deadline, stop)?;
    if count == 0 {
        return if descriptors.is_empty() { Ok(None) } else { Err(protocol("local Control socket closed with an attached descriptor")) };
    }
    if descriptors.len() > 1 {
        return Err(protocol("local Control frame carries more than one descriptor"));
    }
    receive_rest(stream, &mut prefix[count..], deadline, stop)?;
    let size = u32::from_le_bytes(prefix) as usize;
    if size < MIN_FRAME_BYTES || size > buffer.bytes.len() {
        return Err(protocol(format!("local Control frame size {size} is invalid")));
    }
    receive_rest(stream, &mut buffer.bytes[..size], deadline, stop)?;
    Ok(Some(FrameView { payload: &buffer.bytes[..size], descriptor: descriptors.pop() }))
}

/// Receives one frame with its own bytes, for messages outside a transaction.
pub(crate) fn read_frame(stream: &UnixStream, deadline: Instant, stop: &AtomicBool) -> io::Result<Option<Frame>> {
    let mut buffer = FrameBuffer::new(MAX_FRAME_BYTES, false)?;
    Ok(read_frame_into(stream, &mut buffer, deadline, stop)?
        .map(|frame| Frame { payload: frame.payload.to_vec(), descriptor: frame.descriptor }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    fn running() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn a_frame_and_its_descriptor_arrive_together() {
        let (left, right) = UnixStream::pair().unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        let payload = vec![7; 40_000];
        let expected = payload.clone();
        let sender = std::thread::spawn(move || {
            write_frame(&left, &payload, Some(std::os::fd::AsFd::as_fd(&file)), soon(), &running()).unwrap();
            write_frame(&left, b"second", None, soon(), &running()).unwrap();
        });
        let mut buffer = FrameBuffer::new(MAX_FRAME_BYTES, false).unwrap();
        let frame = read_frame_into(&right, &mut buffer, soon(), &running()).unwrap().unwrap();
        assert_eq!(frame.payload, expected);
        assert!(frame.descriptor.is_some());
        let frame = read_frame(&right, soon(), &running()).unwrap().unwrap();
        assert_eq!((frame.payload.as_slice(), frame.descriptor.is_none()), (&b"second"[..], true));
        sender.join().unwrap();
        assert!(read_frame(&right, soon(), &running()).unwrap().is_none());
    }

    #[test]
    fn waits_end_at_the_deadline_and_on_stop() {
        let (_left, right) = UnixStream::pair().unwrap();
        let error = read_frame(&right, Instant::now() + Duration::from_millis(30), &running()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let error = read_frame(&right, soon(), &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn broken_frames_are_errors() {
        for (bytes, expected) in [
            (&[5u8, 0, 0, 0, 1, 2, 3, 4, 5][..], "size 5 is invalid"),
            (&[255, 255, 255, 255][..], "is invalid"),
            (&[6, 0, 0, 0, 1][..], "closed inside a frame"),
            (&[6, 0][..], "closed inside a frame"),
        ] {
            let (mut left, right) = UnixStream::pair().unwrap();
            left.write_all(bytes).unwrap();
            drop(left);
            let error = read_frame(&right, soon(), &running()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn more_than_one_descriptor_is_refused_and_closed() {
        let (left, right) = UnixStream::pair().unwrap();
        let file = std::fs::File::open("/dev/null").unwrap();
        let raw = [file.as_raw_fd(); 2];
        let mut ancillary = Ancillary([0; ANCILLARY_BYTES]);
        let mut prefix = [6u8, 0, 0, 0];
        let mut part = libc::iovec { iov_base: prefix.as_mut_ptr().cast(), iov_len: 4 };
        // SAFETY: test code that builds one valid message with two descriptors.
        unsafe {
            let mut message: libc::msghdr = zeroed();
            message.msg_iov = &mut part;
            message.msg_iovlen = 1;
            message.msg_control = ancillary.0.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(8) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(8) as _;
            libc::CMSG_DATA(header).cast::<[libc::c_int; 2]>().write_unaligned(raw);
            assert_eq!(libc::sendmsg(left.as_raw_fd(), &message, 0), 4);
        }
        assert!(read_frame(&right, soon(), &running()).unwrap_err().to_string().contains("more than one descriptor"));
    }
}
