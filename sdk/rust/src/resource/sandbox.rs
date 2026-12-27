//! Explains why the sandbox of a package refused a socket.
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

const ALTERNATIVES: &str = "; for outbound TCP use the app uplink (open_uplink_tcp), request only sockets authorized by \
    this package's grants, use a declared frontend listener or R2Kernel interfaces, or validate a \
    leader-passed descriptor (R2KERNEL_INHERITED_FDS)";

/// Why a socket could not be created, when the sandbox of this package is the
/// reason. `error` is the error of creating it.
///
/// ```no_run
/// # use r2kernel::resource::sandbox_socket_denial;
/// # fn connect(ctx: &r2kernel::Context<r2kernel::role::App>) -> std::io::Result<std::net::TcpStream> {
/// std::net::TcpStream::connect("192.0.2.1:80").inspect_err(|error| {
///     if let Some(reason) = sandbox_socket_denial(error) {
///         ctx.log().error("Network", reason);
///     }
/// })
/// # }
/// ```
pub fn sandbox_socket_denial(error: &io::Error) -> Option<String> {
    if error.raw_os_error() != Some(libc::EPERM) {
        return None;
    }
    let is_brokered = |name: &str| std::env::var_os(name).is_some_and(|value| value == "brokered");
    explain(is_brokered("R2KERNEL_SANDBOX_NETWORK"), is_brokered("R2KERNEL_SANDBOX_CAN"), is_denied)
}

fn explain(network: bool, can: bool, is_denied: impl Fn(libc::c_int) -> bool) -> Option<String> {
    let mut reasons = Vec::new();
    if network {
        let denied: Vec<_> = [("AF_INET", libc::AF_INET), ("AF_INET6", libc::AF_INET6)].into_iter()
            .filter(|(_, family)| is_denied(*family)).map(|(name, _)| name).collect();
        if !denied.is_empty() {
            reasons.push(format!("socket({}) denied by resources.sandbox.network=brokered{ALTERNATIVES}", denied.join("/")));
        }
    }
    if (network || can) && is_denied(libc::AF_CAN) {
        let policy = if network { "network" } else { "can" };
        reasons.push(format!("socket(AF_CAN) denied by resources.sandbox.{policy}=brokered{ALTERNATIVES}"));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Tries to create a socket: the variables alone do not prove that the filter
/// is active in this process.
fn is_denied(family: libc::c_int) -> bool {
    let (kind, protocol) = if family == libc::AF_CAN { (libc::SOCK_RAW, libc::CAN_RAW) } else { (libc::SOCK_DGRAM, 0) };
    // SAFETY: no pointers; a created socket is owned and closed at once.
    let socket = unsafe { libc::socket(family, kind | libc::SOCK_CLOEXEC, protocol) };
    if socket < 0 {
        return io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    // SAFETY: a new descriptor that nobody else owns.
    drop(unsafe { OwnedFd::from_raw_fd(socket) });
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_only_what_the_sandbox_denies() {
        let all = |_| true;
        let network = explain(true, false, all).unwrap();
        assert!(network.starts_with("socket(AF_INET/AF_INET6) denied by resources.sandbox.network=brokered; for outbound TCP"), "{network}");
        assert!(network.contains("; socket(AF_CAN) denied by resources.sandbox.network=brokered"), "{network}");
        let can = explain(false, true, all).unwrap();
        assert!(can.starts_with("socket(AF_CAN) denied by resources.sandbox.can=brokered"), "{can}");
        assert!(!can.contains("AF_INET"), "{can}");
        let only_v6 = explain(true, true, |family| family == libc::AF_INET6).unwrap();
        assert!(only_v6.starts_with("socket(AF_INET6) denied"), "{only_v6}");
        assert_eq!(explain(false, false, all), None);
        assert_eq!(explain(true, true, |_| false), None);
    }

    #[test]
    fn other_errors_are_not_the_sandbox() {
        assert_eq!(sandbox_socket_denial(&io::Error::from_raw_os_error(libc::ECONNREFUSED)), None);
        assert_eq!(sandbox_socket_denial(&io::Error::other("text")), None);
        // Outside a sandbox a socket can be created.
        assert!(!is_denied(libc::AF_INET));
    }
}
