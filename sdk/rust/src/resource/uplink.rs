//! Outbound TCP connections of an App.
use std::net::{IpAddr, Ipv6Addr};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use serde_json::{json, Map, Value as JsonValue};

use super::{request, Brokered, ResourceBrokerClient};
use crate::error::{Error, Result};

/// The broker may use the whole timeout; its reply gets some time more.
const REPLY_MARGIN: Duration = Duration::from_secs(2);
const MAX_TIMEOUT_MS: u128 = 120_000;
const MAX_HOST_BYTES: usize = 253;

pub(super) fn open(client: &ResourceBrokerClient, host: &str, port: u16, timeout: Duration) -> Result<Brokered<UnixStream>> {
    let host = normalize(host)?;
    if port == 0 {
        return Err(Error::Contract("port must be an integer in 1..65535".into()));
    }
    let timeout_ms = (timeout.as_micros() + 500) / 1000;
    if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(Error::Contract("timeout must be between 0.001 and 120 seconds".into()));
    }
    let opened = request::send(client, "open_uplink_tcp", json!({
        "host": host, "port": port, "timeout_ms": timeout_ms as u64,
    }), Duration::from_millis(timeout_ms as u64) + REPLY_MARGIN)?;
    let problem = |text: &str| Error::Runtime(format!("Invalid app uplink response: {text}"));
    if let Some(text) = metadata_problem(&opened.metadata, &client.lease_id, &host, port) {
        return Err(problem(text));
    }
    if !request::is_unix_stream(&opened.handle, false) {
        return Err(problem("the descriptor is not a nonlistening AF_UNIX stream socket"));
    }
    let opened = opened.map(UnixStream::from);
    if opened.handle.peer_addr().is_err() {
        return Err(problem("the descriptor is not connected"));
    }
    Ok(opened)
}

/// The host as the broker writes it: lowercase and without one final dot.
fn normalize(host: &str) -> Result<String> {
    if !host.is_ascii() || !(1..=MAX_HOST_BYTES).contains(&host.len()) {
        return Err(Error::Contract("host must be an ASCII DNS name or IP literal of 1 to 253 bytes".into()));
    }
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if name.contains(':') {
        if name.parse::<Ipv6Addr>().is_err() {
            return Err(Error::Contract(format!(
                "host {host:?} is not an IPv6 literal (write it without brackets or a zone)")));
        }
    } else if name.split('.').any(str::is_empty)
        || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.')) {
        return Err(Error::Contract(format!("host {host:?} is not a DNS name or an IPv4 literal")));
    }
    Ok(name)
}

/// The first wrong thing in the reply.
fn metadata_problem(metadata: &Map<String, JsonValue>, lease_id: &str, host: &str, port: u16) -> Option<&'static str> {
    let text = |key: &str| metadata.get(key).and_then(JsonValue::as_str);
    let is_connection_id = |id: &str| id.len() == 32 && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if text("kind") != Some("uplink_tcp") {
        Some("metadata kind is not uplink_tcp")
    } else if text("lease_id") != Some(lease_id) {
        Some("metadata lease_id is not this client's lease")
    } else if !text("connection_id").is_some_and(is_connection_id) {
        Some("metadata connection_id is not 32 lowercase hexadecimal digits")
    } else if metadata.get("port").and_then(JsonValue::as_u64) != Some(port.into()) {
        Some("metadata port does not match the request")
    } else if !text("host").is_some_and(|reported| is_same_host(reported, host)) {
        Some("metadata host does not match the request")
    } else {
        None
    }
}

/// The same text, or the same address in another notation.
fn is_same_host(reported: &str, requested: &str) -> bool {
    let address = |text: &str| text.parse::<IpAddr>().ok();
    reported == requested || address(reported).is_some_and(|reported| address(requested) == Some(reported))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_checked_and_written_as_the_broker_does() {
        for (host, sent) in [
            ("API.Example.COM.", "api.example.com"), ("203.0.113.7", "203.0.113.7"), ("robot-2", "robot-2"),
            ("2001:DB8:0::7", "2001:db8:0::7"), ("::ffff:1.2.3.4", "::ffff:1.2.3.4"),
        ] {
            assert_eq!(normalize(host).unwrap(), sent);
        }
        let long = "a".repeat(254);
        for host in ["", ".", "a..b", ".a", "a b", "a_b", "http://a", "a/b", "[::1]", "fe80::1%eth0", "a:80", "\u{e4}.de", &long] {
            assert!(matches!(normalize(host), Err(Error::Contract(_))), "{host:?}");
        }
    }
}
