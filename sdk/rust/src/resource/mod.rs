//! Sockets and device files of a managed package.
//!
//! A managed package runs in a sandbox and may not open every socket or device
//! itself. Its manifest names what it needs, and the resource broker of
//! R2Kernel, a root process, opens it and passes the open file to the program:
//!
//! ```no_run
//! use r2kernel::resource::{CanOptions, ResourceBrokerClient};
//!
//! # fn main() -> r2kernel::Result<()> {
//! let bus = ResourceBrokerClient::new()?.open_can_socket("can0", CanOptions::default())?;
//! println!("connected to {}", bus.metadata["interface"]);
//! // For example `socketcan::CanSocket::from(bus.handle)`.
//! # Ok(())
//! # }
//! ```
//!
//! A request is sent once. After [`Error::Timeout`] it is unknown whether the
//! broker opened something; what arrives later is closed.
mod inherited;
mod request;
mod sandbox;
#[cfg(test)]
mod tests;
mod uplink;

use std::fmt;
use std::fs::File;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::ops::Deref;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value as JsonValue};

use crate::error::{Error, Result};

pub use inherited::{inherited_socket, pass_inherited_sockets, ExpectedSocket, SocketFamily, SocketType};
pub use sandbox::sandbox_socket_denial;

/// Something that the broker opened. It closes when `handle` is dropped.
#[derive(Debug)]
#[non_exhaustive]
pub struct Brokered<T> {
    /// The open socket, stream or file.
    pub handle: T,
    /// What the broker says about it, such as `interface` and `lease_id`.
    pub metadata: Map<String, JsonValue>,
}

impl<T> Brokered<T> {
    fn map<U>(self, convert: impl FnOnce(T) -> U) -> Brokered<U> {
        Brokered { handle: convert(self.handle), metadata: self.metadata }
    }
}

/// How to open a CAN interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CanOptions {
    /// Also receive the frames that this socket sends.
    pub receive_own_messages: bool,
    /// Allow CAN FD frames.
    pub can_fd_frames: bool,
    /// A read without a waiting frame returns `WouldBlock`.
    pub nonblocking: bool,
}

impl Default for CanOptions {
    fn default() -> Self {
        Self { receive_own_messages: false, can_fd_frames: false, nonblocking: true }
    }
}

/// How to open a device file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceOptions {
    /// Open for reading.
    pub read: bool,
    /// Open for writing.
    pub write: bool,
    /// A read without waiting data returns `WouldBlock`.
    pub nonblocking: bool,
}

impl Default for DeviceOptions {
    fn default() -> Self {
        Self { read: true, write: true, nonblocking: true }
    }
}

/// Which web listener of the package to open.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrontendOptions {
    /// `api` or `ws`.
    pub kind: String,
    /// Without an address or a port, the frontend section of the package decides.
    pub bind_host: Option<IpAddr>,
    /// The port to listen on.
    pub bind_port: Option<u16>,
    /// How many connections may wait to be accepted.
    pub backlog: u16,
}

impl Default for FrontendOptions {
    fn default() -> Self {
        Self { kind: "api".into(), bind_host: None, bind_port: None, backlog: 128 }
    }
}

/// The program's end of a web listener. The broker accepts TCP connections at
/// [`address`](Self::address) and relays each one to a Unix connection, which
/// [`accept`](UnixListener::accept) returns.
///
/// Dropping it ends the listener of the broker as well. Keep it as long as the
/// server runs, also when the server got a copy from
/// [`try_clone`](UnixListener::try_clone).
#[derive(Debug)]
pub struct FrontendListener {
    listener: UnixListener,
    address: SocketAddr,
}

impl FrontendListener {
    /// Where browsers and other programs connect.
    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Deref for FrontendListener {
    type Target = UnixListener;

    fn deref(&self) -> &UnixListener {
        &self.listener
    }
}

impl Drop for FrontendListener {
    fn drop(&mut self) {
        // The broker has a copy of this socket, so it notices only a shutdown.
        // SAFETY: a socket that this value owns.
        unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
    }
}

/// Asks the resource broker for what the manifest of the package declares.
///
/// A refusal is [`Error::Refused`]. Its code, if there is one, is stable; the
/// text is for people.
#[derive(Clone, PartialEq, Eq)]
pub struct ResourceBrokerClient {
    lease_id: String,
    socket_path: PathBuf,
}

/// The lease authorizes requests, so logs show only that there is one.
impl fmt::Debug for ResourceBrokerClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ResourceBrokerClient").field("socket_path", &self.socket_path).finish_non_exhaustive()
    }
}

impl ResourceBrokerClient {
    /// Uses the lease that `r2kernel launch run` or `r2kernel deploy up` gave to
    /// this process. A program that was started in another way has none.
    pub fn new() -> Result<Self> {
        let variable = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        Self::from_values(
            variable("R2KERNEL_RESOURCE_LEASE_ID").and_then(|lease| lease.into_string().ok()).unwrap_or_default(),
            variable("R2KERNEL_RESOURCE_SERVICE_SOCKET").map(PathBuf::from),
        )
    }

    fn from_values(lease_id: String, socket_path: Option<PathBuf>) -> Result<Self> {
        if lease_id.is_empty() {
            return Err(Error::Config(
                "R2KERNEL_RESOURCE_LEASE_ID is not set; resource broker access requires r2kernel-launch".into()));
        }
        Ok(Self { lease_id, socket_path: socket_path.unwrap_or_else(|| "/run/r2kernel/resourced.sock".into()) })
    }

    /// The lease of this program, from `R2KERNEL_RESOURCE_LEASE_ID`.
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }

    /// The socket of the broker.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Opens a UDP socket on one network interface, such as
    /// `open_udp_socket("eth0", ([0, 0, 0, 0], 5000))`. Port 0 takes any port.
    pub fn open_udp_socket(&self, interface: &str, bind: impl Into<SocketAddr>) -> Result<Brokered<UdpSocket>> {
        let bind = bind.into();
        Ok(self.request("open_udp_socket", json!({
            "interface": interface, "bind_host": bind.ip().to_string(), "bind_port": bind.port(),
        }))?.map(UdpSocket::from))
    }

    /// Connects to `remote` through one network interface. `bind` is the own
    /// address; `([0, 0, 0, 0], 0)` takes any.
    pub fn open_tcp_stream(
        &self, interface: &str, bind: impl Into<SocketAddr>, remote: impl Into<SocketAddr>,
    ) -> Result<Brokered<TcpStream>> {
        let remote = remote.into();
        Ok(self.open_tcp(interface, bind.into(), Some(remote), 128)?.map(TcpStream::from))
    }

    /// Accepts connections on one network interface. `backlog` connections may
    /// wait to be accepted.
    pub fn open_tcp_listener(
        &self, interface: &str, bind: impl Into<SocketAddr>, backlog: u16,
    ) -> Result<Brokered<TcpListener>> {
        Ok(self.open_tcp(interface, bind.into(), None, backlog)?.map(TcpListener::from))
    }

    fn open_tcp(&self, interface: &str, bind: SocketAddr, remote: Option<SocketAddr>, backlog: u16) -> Result<Brokered<OwnedFd>> {
        self.request("open_tcp_socket", json!({
            "interface": interface, "bind_host": bind.ip().to_string(), "bind_port": bind.port(),
            "connect_host": remote.map(|remote| remote.ip().to_string()), "connect_port": remote.map(|remote| remote.port()),
            "listen": remote.is_none(), "backlog": backlog,
        }))
    }

    /// Opens a raw CAN socket (`AF_CAN`, `CAN_RAW`) that is bound to one CAN
    /// interface. `socketcan::CanSocket` and [`File`] can both be made from it.
    pub fn open_can_socket(&self, interface: &str, options: CanOptions) -> Result<Brokered<OwnedFd>> {
        self.request("open_can_socket", json!({
            "interface": interface, "receive_own_messages": options.receive_own_messages,
            "can_fd_frames": options.can_fd_frames, "nonblocking": options.nonblocking,
        }))
    }

    /// Opens a device file, such as `/dev/ttyUSB0`.
    pub fn open_device(&self, path: &str, options: DeviceOptions) -> Result<Brokered<File>> {
        Ok(self.request("open_device", json!({
            "path": path, "read": options.read, "write": options.write, "nonblocking": options.nonblocking,
        }))?.map(File::from))
    }

    /// Opens an outbound TCP connection of an App through the uplink of the host.
    ///
    /// `host` is a DNS name or an IP address without brackets. The broker looks
    /// the name up, applies the rules of the host and connects within `timeout`,
    /// at most 120 seconds. The host may shorten that, to 30 seconds by
    /// default. The stream is relayed by the broker; give it to a TLS or HTTP
    /// library that accepts an open stream. The codes of a refusal, such as
    /// `app_uplink_off` and `destination_blocked`, are listed in the page about
    /// outbound connections.
    pub fn open_uplink_tcp(&self, host: &str, port: u16, timeout: Duration) -> Result<Brokered<UnixStream>> {
        uplink::open(self, host, port, timeout)
    }

    /// Opens the listener of a web interface of this package.
    pub fn open_frontend_tcp_listener(&self, options: FrontendOptions) -> Result<Brokered<FrontendListener>> {
        let opened = self.request("open_frontend_tcp_listener", json!({
            "kind": options.kind, "bind_host": options.bind_host.map_or(String::new(), |host| host.to_string()),
            "bind_port": options.bind_port.unwrap_or(0), "backlog": options.backlog,
        }))?;
        let refuse = |text: &str| Err(Error::Runtime(format!("R2Kernel frontend {text}")));
        let metadata = &opened.metadata;
        if metadata.get("domain") != Some(&json!("unix")) || metadata.get("transport") != Some(&json!("unix_listener")) {
            return refuse("response must describe a Unix listener relay");
        }
        let host = metadata.get("bind_host").and_then(JsonValue::as_str)
            .filter(|host| matches!(*host, "127.0.0.1" | "::1")).and_then(|host| host.parse::<IpAddr>().ok());
        let port = metadata.get("bind_port").and_then(JsonValue::as_u64).and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0);
        let (Some(host), Some(port)) = (host, port) else {
            return refuse("response has an invalid loopback TCP endpoint");
        };
        if !request::is_unix_stream(&opened.handle, true) {
            return refuse("descriptor must be a listening Unix stream socket");
        }
        Ok(opened.map(|socket| FrontendListener { listener: socket.into(), address: (host, port).into() }))
    }

    /// Sends the request `op` and returns the one descriptor of the reply.
    fn request(&self, op: &str, arguments: JsonValue) -> Result<Brokered<OwnedFd>> {
        request::send(self, op, arguments, request::TIMEOUT)
    }
}
