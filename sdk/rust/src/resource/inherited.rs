//! Brokered sockets that the first program of a package gives to a program that
//! it starts.
//!
//! The broker gives sockets only to the first program of a package, unless the
//! manifest allows more. That program passes them on with
//! [`pass_inherited_sockets`]; the other one takes them with
//! [`inherited_socket`]. The variable `R2KERNEL_INHERITED_FDS` names them, in the
//! same form for all SDKs.
use std::collections::BTreeMap;
use std::io;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value as JsonValue;

use super::request::socket_option;
use crate::error::{Error, Result};
use crate::sync::lock;

const FDS_ENV: &str = "R2KERNEL_INHERITED_FDS";
/// 0 to 2 are the standard streams.
const FIRST_FD: RawFd = 3;

/// The address family of a socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SocketFamily {
    /// IPv4.
    Inet,
    /// IPv6.
    Inet6,
    /// CAN bus.
    Can,
    /// Unix domain socket.
    Unix,
}

impl SocketFamily {
    fn code(self) -> libc::c_int {
        match self {
            Self::Inet => libc::AF_INET,
            Self::Inet6 => libc::AF_INET6,
            Self::Can => libc::AF_CAN,
            Self::Unix => libc::AF_UNIX,
        }
    }
}

/// How a socket carries data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SocketType {
    /// A stream of bytes, such as TCP.
    Stream,
    /// Separate messages, such as UDP.
    Datagram,
    /// Raw packets or CAN frames.
    Raw,
}

impl SocketType {
    fn code(self) -> libc::c_int {
        match self {
            Self::Stream => libc::SOCK_STREAM,
            Self::Datagram => libc::SOCK_DGRAM,
            Self::Raw => libc::SOCK_RAW,
        }
    }
}

/// What a program expects an inherited socket to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExpectedSocket {
    /// The address family.
    pub family: SocketFamily,
    /// How it carries data.
    pub socket_type: SocketType,
    /// Whether it accepts connections.
    pub is_listening: bool,
    /// The own port, for [`SocketFamily::Inet`] and [`SocketFamily::Inet6`].
    pub port: Option<u16>,
}

impl ExpectedSocket {
    /// A socket that does not listen, on any port.
    pub fn new(family: SocketFamily, socket_type: SocketType) -> Self {
        Self { family, socket_type, is_listening: false, port: None }
    }

    /// A stream socket that listens.
    pub fn listener(family: SocketFamily) -> Self {
        Self { is_listening: true, ..Self::new(family, SocketType::Stream) }
    }
}

fn is_kind(name: &str) -> bool {
    name.len() <= 128 && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
}

/// `step` names the failed check, with the names of the other SDKs.
fn failed(step: &str, kind: &str, detail: impl std::fmt::Display) -> Error {
    Error::Config(format!("inherited fd {kind}: {step}: {detail}"))
}

fn read_mapping(text: &str, kind: &str) -> Result<BTreeMap<String, RawFd>> {
    let invalid = |detail: String| failed("env_invalid", kind, detail);
    let value: JsonValue = serde_json::from_str(text).map_err(|error| invalid(format!("{FDS_ENV} is not valid JSON ({error})")))?;
    let JsonValue::Object(entries) = value else {
        return Err(invalid("value must be a JSON object of kind to fd".into()));
    };
    let mut mapping = BTreeMap::new();
    for (name, value) in &entries {
        if !is_kind(name) {
            return Err(invalid(format!("invalid kind {name:?}")));
        }
        let fd = value.as_i64().and_then(|fd| RawFd::try_from(fd).ok()).filter(|fd| *fd >= FIRST_FD)
            .ok_or_else(|| invalid(format!("kind {name:?} has fd {value}; an integer in {FIRST_FD}..{} is required", RawFd::MAX)))?;
        if let Some((other, _)) = mapping.iter().find(|(_, known)| **known == fd) {
            return Err(invalid(format!("kinds {other:?} and {name:?} name the same fd {fd}")));
        }
        mapping.insert(name.clone(), fd);
    }
    Ok(mapping)
}

/// Takes the socket `kind`, such as `frontend.api`, that the program before this
/// one passed on.
///
/// The first successful call gets the socket and a second one is refused, because
/// a socket has one owner. A socket that is not as `expected` stays untouched.
pub fn inherited_socket(kind: &str, expected: ExpectedSocket) -> Result<OwnedFd> {
    if expected.is_listening && expected.socket_type != SocketType::Stream {
        return Err(Error::Contract("only a stream socket can be listening".into()));
    }
    if expected.port.is_some() && !matches!(expected.family, SocketFamily::Inet | SocketFamily::Inet6) {
        return Err(Error::Contract("only a socket of the family Inet or Inet6 has a port".into()));
    }
    let text = match std::env::var(FDS_ENV) {
        Ok(text) => text,
        Err(std::env::VarError::NotPresent) => return Err(failed("env_missing", kind, format!("{FDS_ENV} is not set"))),
        Err(error) => return Err(failed("env_invalid", kind, error)),
    };
    let fd = *read_mapping(&text, kind)?.get(kind)
        .ok_or_else(|| failed("kind_missing", kind, format!("{FDS_ENV} has no entry for this kind")))?;

    static TAKEN: Mutex<Vec<RawFd>> = Mutex::new(Vec::new());
    let mut taken = lock(&TAKEN);
    if taken.contains(&fd) {
        return Err(failed("already_taken", kind, format!("fd {fd} has an owner in this program")));
    }
    check(fd, kind, expected)?;
    set_close_on_exec(fd, true).map_err(|error| failed("not_socket", kind, error))?;
    taken.push(fd);
    // SAFETY: an open socket that only the variable names, and TAKEN makes this its only owner.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Compares the socket with the expectation without changing it.
fn check(fd: RawFd, kind: &str, expected: ExpectedSocket) -> Result<()> {
    let not_socket = |detail: String| failed("not_socket", kind, detail);
    let option = |option| socket_option(&fd, option).map_err(|error| not_socket(match error.raw_os_error() {
        Some(libc::ENOTSOCK) => format!("fd {fd} is not a socket"),
        _ => format!("fd {fd} cannot be inspected: {error}"),
    }));
    let family = option(libc::SO_DOMAIN)?;
    if family != expected.family.code() {
        return Err(failed("family_mismatch", kind,
            format!("fd {fd} has address family {family}, expected {}", expected.family.code())));
    }
    let socket_type = option(libc::SO_TYPE)?;
    if socket_type != expected.socket_type.code() {
        return Err(failed("type_mismatch", kind,
            format!("fd {fd} has socket type {socket_type}, expected {}", expected.socket_type.code())));
    }
    let is_listening = option(libc::SO_ACCEPTCONN)? != 0;
    if is_listening != expected.is_listening {
        let text = |is_listening| if is_listening { "listening" } else { "not listening" };
        return Err(failed("listening_mismatch", kind,
            format!("fd {fd} is {}, expected {}", text(is_listening), text(expected.is_listening))));
    }
    if let Some(expected) = expected.port {
        // SAFETY: the calls above found an open socket at this number.
        let copy = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned().map_err(|error| not_socket(error.to_string()))?;
        // Only the own address is read, which every kind of IP socket has.
        let port = UdpSocket::from(copy).local_addr().map_err(|error| not_socket(error.to_string()))?.port();
        if port != expected {
            return Err(failed("port_mismatch", kind, format!("fd {fd} is bound to port {port}, expected {expected}")));
        }
    }
    Ok(())
}

fn set_close_on_exec(fd: RawFd, is_set: bool) -> io::Result<()> {
    // SAFETY: no pointers; a wrong number is an error.
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, if is_set { libc::FD_CLOEXEC } else { 0 }) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Passes sockets to the program that `command` starts.
///
/// ```no_run
/// use std::os::fd::AsFd;
/// use r2kernel::resource::{pass_inherited_sockets, FrontendOptions, ResourceBrokerClient};
///
/// # fn main() -> r2kernel::Result<()> {
/// let web = ResourceBrokerClient::new()?.open_frontend_tcp_listener(FrontendOptions::default())?;
/// let mut command = std::process::Command::new("bin/web-server");
/// pass_inherited_sockets(&mut command, &[("frontend.api", web.handle.as_fd())])?;
/// let server = command.spawn()?;
/// # Ok(())
/// # }
/// ```
///
/// `command` keeps copies of the sockets until it is dropped.
pub fn pass_inherited_sockets(command: &mut Command, sockets: &[(&str, BorrowedFd<'_>)]) -> Result<()> {
    let mut copies = BTreeMap::new();
    for (kind, socket) in sockets {
        if !is_kind(kind) {
            return Err(failed("env_invalid", kind, format!("invalid kind {kind:?}")));
        }
        // SAFETY: no pointers; the result is checked before it is owned.
        let copy = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, FIRST_FD) };
        if copy < 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: a new descriptor that nobody else owns.
        let copy = unsafe { OwnedFd::from_raw_fd(copy) };
        if copies.insert(kind.to_string(), copy).is_some() {
            return Err(failed("env_invalid", kind, "the kind is given twice"));
        }
    }
    let mapping: serde_json::Map<_, _> = copies.iter().map(|(kind, copy)| (kind.clone(), copy.as_raw_fd().into())).collect();
    command.env(FDS_ENV, JsonValue::Object(mapping).to_string());
    // SAFETY: between fork and exec the closure only calls fcntl, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || copies.values().try_for_each(|copy| set_close_on_exec(copy.as_raw_fd(), false)));
    }
    Ok(())
}
