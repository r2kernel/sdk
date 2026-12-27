use std::io::{BufRead, BufReader, Read, Write};
use std::mem::zeroed;
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use super::*;
use crate::manifest::test_support::{child_case, run_in_child, TestDirectory};

const LEASE: &str = "private-test-lease";
const SECOND: Duration = Duration::from_secs(1);

/// A broker for one request. It sends `parts`, each with some copies of one
/// descriptor, and returns the request.
struct FakeBroker {
    _directory: TestDirectory,
    client: ResourceBrokerClient,
    server: JoinHandle<JsonValue>,
}

fn send_with(stream: &UnixStream, bytes: &[u8], descriptor: &OwnedFd, copies: usize) {
    if copies == 0 {
        // A client that refused the reply has closed the connection.
        let _ = (&*stream).write_all(bytes);
        return;
    }
    let size = (copies * size_of::<libc::c_int>()) as libc::c_uint;
    let mut part = libc::iovec { iov_base: bytes.as_ptr().cast_mut().cast(), iov_len: bytes.len() };
    // SAFETY: plain values and a control buffer of the size that the macros ask for.
    unsafe {
        let mut control = vec![0u64; (libc::CMSG_SPACE(size) as usize).div_ceil(8)];
        let mut message: libc::msghdr = zeroed();
        message.msg_iov = &mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(size) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size) as _;
        for index in 0..copies {
            libc::CMSG_DATA(header).cast::<libc::c_int>().add(index).write_unaligned(descriptor.as_raw_fd());
        }
        assert_eq!(libc::sendmsg(stream.as_raw_fd(), &message, libc::MSG_NOSIGNAL), bytes.len() as isize);
    }
}

impl FakeBroker {
    fn new(passed: impl Into<OwnedFd>, parts: Vec<(Vec<u8>, usize)>) -> Self {
        let directory = TestDirectory::new();
        let path = directory.path().join("broker.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let passed = passed.into();
        let server = thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(5 * SECOND)).unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            for (bytes, copies) in parts {
                send_with(&stream, &bytes, &passed, copies);
                // Separate reads for the client.
                thread::sleep(Duration::from_millis(5));
            }
            serde_json::from_str(&request).unwrap()
        });
        Self { _directory: directory, client: ResourceBrokerClient::from_values(LEASE.into(), Some(path)).unwrap(), server }
    }

    fn answering(passed: impl Into<OwnedFd>, reply: &JsonValue) -> Self {
        Self::new(passed, vec![(format!("{reply}\n").into_bytes(), 1)])
    }

    fn request(self) -> JsonValue {
        self.server.join().unwrap()
    }
}

/// Our end reads the end of the stream only when every copy of the passed end
/// is closed.
fn assert_closed(mut probe: UnixStream) {
    probe.set_read_timeout(Some(2 * SECOND)).unwrap();
    assert_eq!(probe.read(&mut [0]).unwrap(), 0);
}

fn is_close_on_exec(socket: &impl AsRawFd) -> bool {
    // SAFETY: no pointers.
    unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
}

#[test]
fn a_client_needs_a_lease_and_does_not_show_it() {
    let error = ResourceBrokerClient::from_values(String::new(), None).unwrap_err();
    assert!(matches!(&error, Error::Config(text) if text.contains("R2KERNEL_RESOURCE_LEASE_ID is not set")), "{error}");
    let client = ResourceBrokerClient::from_values(LEASE.into(), None).unwrap();
    assert_eq!((client.lease_id(), client.socket_path()), (LEASE, Path::new("/run/r2kernel/resourced.sock")));
    assert!(!format!("{client:?}").contains(LEASE));
}

#[test]
fn a_reply_in_pieces_gives_one_usable_device() {
    for with_descriptor in [0, 1] {
        let (passed, mut probe) = UnixStream::pair().unwrap();
        let part = |index, text: &str| (text.as_bytes().to_vec(), usize::from(index == with_descriptor));
        let broker = FakeBroker::new(passed, vec![part(0, r#"{"ok":t"#), part(1, "rue,\"result\":{\"device\":\"private\"}}\n")]);
        let mut opened = broker.client.open_device("/dev/null", DeviceOptions::default()).unwrap();
        assert_eq!(broker.request(), json!({
            "op": "open_device", "lease_id": LEASE, "path": "/dev/null", "read": true, "write": true, "nonblocking": true,
        }));
        assert_eq!(JsonValue::Object(opened.metadata), json!({"device": "private"}));
        assert!(is_close_on_exec(&opened.handle));
        opened.handle.write_all(b"usable").unwrap();
        let mut received = [0; 6];
        probe.read_exact(&mut received).unwrap();
        assert_eq!(&received, b"usable");
        drop(opened.handle);
        assert_closed(probe);
    }
}

#[test]
fn a_wrong_reply_closes_everything_that_came_with_it() {
    let one = |text: &str, copies| vec![(text.as_bytes().to_vec(), copies)];
    let cases = [
        (one("{\"ok\":false,\"error\":\"denied\"}\n", 1), "refused: denied"),
        (one("{\"ok\":false}\n", 0), "refused: R2Kernel resource request failed"),
        (one("{\"ok\":false,\"error\":\"off\",\"error_code\":\"app_uplink_off\"}\n", 0), "refused (app_uplink_off): off"),
        (one("{\"ok\":false,\"error\":\"off\",\"error_code\":7}\n", 0), "refused: off"),
        (vec![(b"{\"ok\":true,\"result\":{".to_vec(), 1), (b"bad json}\n".to_vec(), 0)], "Malformed R2Kernel resource response:"),
        (vec![(b"{\"ok\":true,\"result\":{\"name\":\"\xff\"}}\n".to_vec(), 1)], "Malformed R2Kernel resource response:"),
        (one("{\"ok\":true,\"result\":{}}", 1), "ended before a complete line"),
        (one("{\"ok\":true,\"result\":{}}\n", 2), "ancillary descriptors"),
        (vec![(b"{\"ok\":".to_vec(), 1), (b"true,\"result\":{}}\n".to_vec(), 1)], "ancillary descriptors"),
        // More than the client has room for.
        (one("{\"ok\":true,\"result\":{}}\n", 80), "ancillary descriptors"),
        (one("{\"ok\":true,\"result\":{}}\n", 0), "did not include a file descriptor"),
        (one("[]\n", 1), "Malformed R2Kernel resource response"),
        (one("{\"ok\":1,\"result\":{}}\n", 1), "Malformed R2Kernel resource response"),
        (one("{\"ok\":true,\"result\":[]}\n", 1), "Malformed R2Kernel resource response result"),
        (one("{\"ok\":true,\"result\":{}}\n{}\n", 1), "exactly one response"),
        (vec![(b"{\"ok\":true,\"result\":{\"data\":\"".to_vec(), 1), (vec![b'x'; 1024 * 1024], 0), (b"\"}}\n".to_vec(), 0)],
            "exceeds 1 MiB"),
    ];
    for (parts, expected) in cases {
        let (passed, probe) = UnixStream::pair().unwrap();
        let broker = FakeBroker::new(passed, parts);
        let error = broker.client.open_device("/dev/null", DeviceOptions::default()).unwrap_err();
        assert!(error.to_string().contains(expected), "{error} instead of {expected}");
        broker.request();
        assert_closed(probe);
    }
}

#[test]
fn progress_does_not_extend_the_time_of_a_request() {
    let (passed, probe) = UnixStream::pair().unwrap();
    let parts = (0..100).map(|index| (b" ".to_vec(), usize::from(index == 0))).collect();
    let broker = FakeBroker::new(passed, parts);
    let started = Instant::now();
    let error = request::send(&broker.client, "open_device", json!({}), Duration::from_millis(100)).unwrap_err();
    assert_eq!(error, Error::Timeout("R2Kernel resource request deadline exceeded".into()));
    assert!((Duration::from_millis(100)..Duration::from_millis(400)).contains(&started.elapsed()), "{:?}", started.elapsed());
    broker.request();
    assert_closed(probe);
}

#[test]
fn a_missing_broker_is_named() {
    let client = ResourceBrokerClient::from_values(LEASE.into(), Some("/nonexistent/broker.sock".into())).unwrap();
    let error = client.open_can_socket("can0", CanOptions::default()).unwrap_err();
    assert!(matches!(&error, Error::Runtime(text) if text.contains("/nonexistent/broker.sock")), "{error}");
}

#[test]
fn every_socket_is_asked_for_as_the_other_sdks_do() {
    let reply = json!({"ok": true, "result": {"interface": "eth0"}});
    let ask = |passed: OwnedFd, open: &dyn Fn(&ResourceBrokerClient)| {
        let broker = FakeBroker::answering(passed, &reply);
        open(&broker.client);
        broker.request()
    };
    let any = ([0, 0, 0, 0], 0);

    let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = udp.local_addr().unwrap();
    assert_eq!(ask(udp.into(), &|client| {
        let opened = client.open_udp_socket("eth0", ([0, 0, 0, 0], 5000)).unwrap();
        assert_eq!(opened.handle.local_addr().unwrap(), address);
        assert_eq!(opened.metadata["interface"], "eth0");
    }), json!({"op": "open_udp_socket", "lease_id": LEASE, "interface": "eth0", "bind_host": "0.0.0.0", "bind_port": 5000}));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let connected = TcpStream::connect(address).unwrap();
    assert_eq!(ask(connected.into(), &|client| {
        let opened = client.open_tcp_stream("eth0", any, ([10, 0, 0, 5], 502)).unwrap();
        assert_eq!(opened.handle.peer_addr().unwrap(), address);
    }), json!({"op": "open_tcp_socket", "lease_id": LEASE, "interface": "eth0", "bind_host": "0.0.0.0", "bind_port": 0,
        "connect_host": "10.0.0.5", "connect_port": 502, "listen": false, "backlog": 128}));

    assert_eq!(ask(listener.into(), &|client| {
        let opened = client.open_tcp_listener("eth0", "[::1]:7000".parse::<SocketAddr>().unwrap(), 4).unwrap();
        assert_eq!(opened.handle.local_addr().unwrap(), address);
    }), json!({"op": "open_tcp_socket", "lease_id": LEASE, "interface": "eth0", "bind_host": "::1", "bind_port": 7000,
        "connect_host": null, "connect_port": null, "listen": true, "backlog": 4}));

    let options = CanOptions { can_fd_frames: true, ..CanOptions::default() };
    assert_eq!(ask(UnixDatagram::unbound().unwrap().into(), &|client| {
        client.open_can_socket("can0", options).unwrap();
    }), json!({"op": "open_can_socket", "lease_id": LEASE, "interface": "can0", "receive_own_messages": false,
        "can_fd_frames": true, "nonblocking": true}));
}

fn frontend_reply() -> JsonValue {
    json!({"ok": true, "result": {"domain": "unix", "transport": "unix_listener", "bind_host": "127.0.0.1", "bind_port": 18091}})
}

#[test]
fn a_frontend_listener_accepts_and_its_end_reaches_the_broker() {
    let directory = TestDirectory::new();
    let path = directory.path().join("frontend.sock");
    let kept_by_the_broker = UnixListener::bind(&path).unwrap();
    let broker = FakeBroker::answering(kept_by_the_broker.try_clone().unwrap(), &frontend_reply());
    let opened = broker.client.open_frontend_tcp_listener(FrontendOptions::default()).unwrap();
    assert_eq!(broker.request(), json!({
        "op": "open_frontend_tcp_listener", "lease_id": LEASE, "kind": "api", "bind_host": "", "bind_port": 0, "backlog": 128,
    }));
    assert_eq!(opened.handle.address(), ([127, 0, 0, 1], 18091).into());
    let mut peer = UnixStream::connect(&path).unwrap();
    opened.handle.accept().unwrap().0.write_all(b"frontend").unwrap();
    let mut received = String::new();
    peer.read_to_string(&mut received).unwrap();
    assert_eq!(received, "frontend");

    drop(opened);
    let mut state = libc::pollfd { fd: kept_by_the_broker.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one valid entry.
    assert_eq!(unsafe { libc::poll(&mut state, 1, 1000) }, 1);
    assert_ne!(state.revents & libc::POLLHUP, 0);
}

#[test]
fn a_frontend_reply_must_describe_and_carry_a_unix_listener() {
    let open = |passed: OwnedFd, reply: &JsonValue| {
        let broker = FakeBroker::answering(passed, reply);
        let opened = broker.client.open_frontend_tcp_listener(FrontendOptions {
            kind: "ws".into(), bind_host: Some([127, 0, 0, 1].into()), bind_port: Some(18091), backlog: 5,
        });
        let request = broker.request();
        assert_eq!((&request["kind"], &request["bind_host"], &request["bind_port"], &request["backlog"]),
            (&json!("ws"), &json!("127.0.0.1"), &json!(18091), &json!(5)));
        opened.unwrap_err().to_string()
    };
    for (key, value) in [
        ("domain", json!("inet")), ("domain", json!(null)), ("transport", json!("tcp_listener")), ("bind_host", json!("0.0.0.0")),
        ("bind_port", json!(true)), ("bind_port", json!("18091")), ("bind_port", json!(1.5)), ("bind_port", json!(0)),
        ("bind_port", json!(65536)),
    ] {
        let (passed, probe) = UnixStream::pair().unwrap();
        let mut reply = frontend_reply();
        reply["result"][key] = value;
        let error = open(passed.into(), &reply);
        assert!(error.starts_with("R2Kernel frontend response"), "{error}");
        assert_closed(probe);
    }
    for passed in [
        TcpListener::bind("127.0.0.1:0").unwrap().into(), UnixStream::pair().unwrap().0.into(),
        UnixDatagram::unbound().unwrap().into(), OwnedFd::from(File::open("/dev/null").unwrap()),
    ] {
        let error = open(passed, &frontend_reply());
        assert_eq!(error, "R2Kernel frontend descriptor must be a listening Unix stream socket");
    }
}

fn uplink_reply(changes: JsonValue) -> JsonValue {
    let mut reply = json!({"ok": true, "result": {
        "kind": "uplink_tcp", "connection_id": "0123456789abcdef".repeat(2), "lease_id": LEASE, "host": "api.example.com",
        "port": 443, "remote_address": "203.0.113.7", "interface": "eth0",
    }});
    for (key, value) in changes.as_object().unwrap() {
        reply["result"][key] = value.clone();
    }
    reply
}

#[test]
fn an_uplink_is_a_stream_to_the_named_host() {
    for (host, sent, reported, timeout, timeout_ms) in [
        ("API.Example.COM.", "api.example.com", "api.example.com", 10 * SECOND, 10_000),
        ("2001:DB8:0::7", "2001:db8:0::7", "2001:db8::7", Duration::from_micros(500), 1),
        ("203.0.113.7", "203.0.113.7", "203.0.113.7", 120 * SECOND, 120_000),
    ] {
        let (passed, mut probe) = UnixStream::pair().unwrap();
        let broker = FakeBroker::answering(passed, &uplink_reply(json!({"host": reported})));
        let mut opened = broker.client.open_uplink_tcp(host, 443, timeout).unwrap();
        assert_eq!(broker.request(), json!({
            "op": "open_uplink_tcp", "lease_id": LEASE, "host": sent, "port": 443, "timeout_ms": timeout_ms,
        }));
        opened.handle.write_all(b"request").unwrap();
        let mut received = [0; 7];
        probe.read_exact(&mut received).unwrap();
        assert_eq!((&received, &opened.metadata["interface"]), (b"request", &json!("eth0")));
        drop(opened);
        assert_closed(probe);
    }
}

#[test]
fn an_uplink_reply_must_match_the_request() {
    for change in [
        json!({"kind": "approved_tcp_stream"}), json!({"kind": null}), json!({"lease_id": "foreign"}), json!({"lease_id": null}),
        json!({"connection_id": ""}), json!({"connection_id": "A".repeat(32)}), json!({"connection_id": "1".repeat(31)}),
        json!({"connection_id": "g".repeat(32)}), json!({"connection_id": 123}),
        json!({"port": 444}), json!({"port": "443"}), json!({"port": 443.0}), json!({"port": true}), json!({"port": null}),
        json!({"host": "other.example.com"}), json!({"host": "API.example.com"}), json!({"host": "203.0.113.7"}), json!({"host": 1}),
    ] {
        let (passed, probe) = UnixStream::pair().unwrap();
        let broker = FakeBroker::answering(passed, &uplink_reply(change));
        let error = broker.client.open_uplink_tcp("api.example.com", 443, SECOND).unwrap_err().to_string();
        assert!(error.starts_with("Invalid app uplink response: metadata"), "{error}");
        broker.request();
        assert_closed(probe);
    }
    let directory = TestDirectory::new();
    let listening = UnixListener::bind(directory.path().join("listener.sock")).unwrap();
    // SAFETY: a new descriptor that nobody else owns.
    let unconnected = unsafe { OwnedFd::from_raw_fd(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)) };
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    for passed in [
        TcpStream::connect(server.local_addr().unwrap()).unwrap().into(), listening.into(), unconnected,
        UnixDatagram::pair().unwrap().0.into(), OwnedFd::from(File::open("/dev/null").unwrap()),
    ] {
        let broker = FakeBroker::answering(passed, &uplink_reply(json!({})));
        let error = broker.client.open_uplink_tcp("api.example.com", 443, SECOND).unwrap_err().to_string();
        assert!(error.starts_with("Invalid app uplink response: the descriptor is not"), "{error}");
        broker.request();
    }
}

#[test]
fn wrong_uplink_arguments_are_refused_before_a_request() {
    let client = ResourceBrokerClient::from_values(LEASE.into(), Some("/nonexistent/broker.sock".into())).unwrap();
    for (host, port, timeout) in [
        ("a b", 443, SECOND), ("a.example", 0, SECOND), ("a.example", 443, Duration::ZERO),
        ("a.example", 443, Duration::from_micros(499)), ("a.example", 443, Duration::from_millis(120_001)),
        ("a.example", 443, Duration::MAX),
    ] {
        let error = client.open_uplink_tcp(host, port, timeout).unwrap_err();
        assert!(matches!(error, Error::Contract(_)), "{host} {port} {timeout:?}: {error}");
    }
}

const WEB: ExpectedSocket =
    ExpectedSocket { family: SocketFamily::Inet, socket_type: SocketType::Stream, is_listening: true, port: None };

#[test]
fn a_program_takes_a_socket_that_was_passed_to_it() {
    const NAME: &str = "resource::tests::a_program_takes_a_socket_that_was_passed_to_it";
    let Some(port) = child_case() else {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let other = UnixDatagram::unbound().unwrap();
        let port = listener.local_addr().unwrap().port();
        run_in_child(NAME, &port.to_string(), |command| {
            pass_inherited_sockets(command, &[("frontend.api", listener.as_fd()), ("other", other.as_fd())]).unwrap();
        });
        assert!(is_close_on_exec(&listener), "the own socket must not change");
        return;
    };
    let port: u16 = port.parse().unwrap();
    let step = |kind, expected| match inherited_socket(kind, expected) {
        Err(Error::Config(text)) => text.split(": ").nth(1).unwrap().to_string(),
        other => panic!("{other:?}"),
    };
    assert_eq!(step("frontend.ws", WEB), "kind_missing");
    assert_eq!(step("frontend.api", ExpectedSocket { family: SocketFamily::Inet6, ..WEB }), "family_mismatch");
    assert_eq!(step("frontend.api", ExpectedSocket { socket_type: SocketType::Datagram, is_listening: false, ..WEB }), "type_mismatch");
    assert_eq!(step("frontend.api", ExpectedSocket { is_listening: false, ..WEB }), "listening_mismatch");
    assert_eq!(step("frontend.api", ExpectedSocket { port: Some(port ^ 1), ..WEB }), "port_mismatch");
    for wrong in [
        ExpectedSocket { socket_type: SocketType::Raw, ..WEB },
        ExpectedSocket { family: SocketFamily::Unix, port: Some(1), ..WEB },
    ] {
        assert!(matches!(inherited_socket("frontend.api", wrong), Err(Error::Contract(_))));
    }

    // None of the failures took or changed the socket.
    let listener = TcpListener::from(inherited_socket("frontend.api", ExpectedSocket { port: Some(port), ..WEB }).unwrap());
    assert!(is_close_on_exec(&listener));
    let _client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    listener.accept().unwrap();
    assert_eq!(step("frontend.api", WEB), "already_taken");
    inherited_socket("other", ExpectedSocket { family: SocketFamily::Unix, socket_type: SocketType::Datagram, is_listening: false, port: None })
        .unwrap();
}

#[test]
fn a_wrong_list_of_sockets_is_refused() {
    const NAME: &str = "resource::tests::a_wrong_list_of_sockets_is_refused";
    let Some(expected) = child_case() else {
        for (list, expected) in [
            (None, "env_missing"), (Some(""), "env_invalid"), (Some("[]"), "env_invalid"), (Some("{\"bad kind\": 7}"), "env_invalid"),
            (Some("{\"frontend.api\": true}"), "env_invalid"), (Some("{\"frontend.api\": 7.0}"), "env_invalid"),
            (Some("{\"frontend.api\": 07}"), "env_invalid"), (Some("{\"frontend.api\": 2}"), "env_invalid"),
            (Some("{\"frontend.api\": 2147483648}"), "env_invalid"), (Some("{\"frontend.api\": 7, \"b\": 7}"), "env_invalid"),
            (Some("{}"), "kind_missing"), (Some("{\"frontend.api\": 2147483647}"), "not_socket"),
        ] {
            run_in_child(NAME, expected, |command| {
                match list {
                    Some(list) => command.env("R2KERNEL_INHERITED_FDS", list),
                    None => command.env_remove("R2KERNEL_INHERITED_FDS"),
                };
            });
        }
        return;
    };
    let error = inherited_socket("frontend.api", WEB).unwrap_err().to_string();
    assert!(error.starts_with(&format!("inherited fd frontend.api: {expected}: ")), "{error}");
}

#[test]
fn only_proper_names_can_be_passed() {
    let socket = UnixDatagram::unbound().unwrap();
    let long = "a".repeat(129);
    for kinds in [vec![""], vec!["a b"], vec![".a"], vec![&*long], vec!["a", "a"]] {
        let sockets: Vec<_> = kinds.iter().map(|kind| (*kind, socket.as_fd())).collect();
        let error = pass_inherited_sockets(&mut std::process::Command::new("true"), &sockets).unwrap_err();
        assert!(error.to_string().contains("env_invalid"), "{kinds:?}: {error}");
    }
}
