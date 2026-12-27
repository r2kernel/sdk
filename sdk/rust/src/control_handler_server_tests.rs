//! The handler server of a running subsystem: how it ends, and that nobody can
//! block it. Each test runs in its own process (see `run_in_own_group`).
use super::*;
use crate::fake_control::{provides, run_in_own_group, FakeControl, Scene, Script};
use crate::msg::core::common::primitive::v1::Int32Value;
use crate::role::Component;
use crate::{Context, DeviceState, OperationCall, Running};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;

const ENDPOINTS: &str = "controls: [hold, echo], procedures: [wait, step], operations: [work, run]";
/// The handlers of each kind that never end on their own.
const HOLDING: [&str; 3] = ["hold", "procedure.call_typed/wait", "operation.start_typed/work"];

/// A subsystem whose `HOLDING` endpoints wait for `release`.
struct Provider {
    subsystem: Running<Script>,
    control: FakeControl,
    /// The handlers that started.
    started: Receiver<&'static str>,
    release: Arc<AtomicBool>,
    _scene: Scene,
}

struct Handlers {
    started: Mutex<Sender<&'static str>>,
    release: Arc<AtomicBool>,
}

impl Handlers {
    fn hold(&self, name: &'static str) {
        self.started.lock().unwrap().send(name).unwrap();
        while !self.release.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn register(self: &Arc<Self>, ctx: &Context<Component>) -> crate::Result<()> {
        let started = |handlers: &Arc<Self>| { let handlers = Arc::clone(handlers); move |name| handlers.started.lock().unwrap().send(name).unwrap() };
        let (hold, echo) = (Arc::clone(self), started(self));
        ctx.register_raw_control_endpoint("hold", move |_, bytes| { hold.hold("control"); Ok((0, bytes.to_vec())) })?;
        ctx.register_raw_control_endpoint("echo", move |_, bytes| { echo("echo"); Ok((0, bytes.to_vec())) })?;
        let (hold, echo) = (Arc::clone(self), started(self));
        ctx.register_procedure("wait", move |_, request: Int32Value| { hold.hold("procedure"); Ok(request) })?;
        ctx.register_procedure("step", move |_, request: Int32Value| { echo("echo"); Ok(request) })?;
        let (hold, echo) = (Arc::clone(self), started(self));
        ctx.register_operation("work", move |_: &OperationCall<_, Int32Value>, request: Int32Value| { hold.hold("operation"); Ok(request) })?;
        ctx.register_operation("run", move |_: &OperationCall<_, Int32Value>, request: Int32Value| { echo("echo"); Ok(request) })
    }
}

impl Provider {
    fn new(name: &str, terminate: impl Fn(&Context<Component>) -> crate::Result<()> + Send + Sync + 'static) -> Self {
        let scene = Scene::new(name);
        let control = scene.control();
        let (sender, started) = channel();
        let release = Arc::new(AtomicBool::new(false));
        let handlers = Arc::new(Handlers { started: Mutex::new(sender), release: Arc::clone(&release) });
        let subsystem = scene.subsystem(&format!("qa.rust.{name}"), &provides(ENDPOINTS), Script {
            initialize: Box::new(move |ctx| handlers.register(ctx)), terminate: Box::new(terminate), ..Script::default()
        });
        subsystem.initialize().unwrap();
        subsystem.start().unwrap();
        Self { subsystem, control, started, release, _scene: scene }
    }

    fn endpoint(&self) -> String {
        let registration = self.control.requests().into_iter().find(|request| request["cmd"] == "register_control_handler");
        registration.unwrap()["endpoint"].as_str().unwrap().into()
    }

    fn caller(&self) -> Caller {
        Caller { endpoint: self.endpoint(), payload: self.payload() }
    }

    fn payload(&self) -> Vec<u8> {
        self.subsystem.context().runtime.registry().unwrap().encode(&Int32Value { value: 7 }).unwrap()
    }
}

/// Speaks to the handler socket as Control does.
#[derive(Clone)]
struct Caller {
    endpoint: String,
    payload: Vec<u8>,
}

struct Lane(UnixStream, ConnectionMemory, Arc<Metrics>);

impl Caller {
    fn send(&self, topic: &str, payload: &[u8]) -> ClientResult<Lane> {
        let metrics = tests::metrics();
        let mut stream = UnixStream::connect(&self.endpoint)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut memory = ConnectionMemory::new(Arc::clone(&metrics))?;
        memory.write(payload)?;
        let mut frame = Vec::new();
        append_header(&mut frame, KIND_HANDLER_REQ);
        append_string(&mut frame, "component.caller");
        append_string(&mut frame, topic);
        append_i64(&mut frame, 123);
        append_f32(&mut frame, 1.0);
        append_f32(&mut frame, 1000.0);
        append_ticket(&mut frame, 10_000_000_000);
        append_lease(&mut frame, &memory, payload.len());
        send(&mut stream, &frame, Some(memory.descriptor()), &metrics)?;
        Ok(Lane(stream, memory, metrics))
    }

    /// The status and the payload of the answer.
    fn ask(&self, topic: &str) -> Result<(u16, Vec<u8>), String> {
        let is_json = matches!(topic, "procedure.call" | "operation.start");
        let payload = if is_json { br#"{"procedure":"step","operation":"run","request_id":"r"}"# } else { self.payload.as_slice() };
        self.send(topic, payload).and_then(Lane::answer).map_err(|error| error.to_string())
    }
}

impl Lane {
    fn answer(mut self) -> ClientResult<(u16, Vec<u8>)> {
        let frame = receive(&mut self.0, &self.2)?.ok_or("closed without an answer")?;
        require_header(&frame.payload, KIND_HANDLER_RESP)?;
        let mut position = 6;
        let status = read_u16(&frame.payload, &mut position)?;
        read_i64(&frame.payload, &mut position)?;
        Ok((status, read_lease(&frame.payload, &mut position, frame.descriptor, &mut self.1)?))
    }
}

/// Runs one ignored test of this file in its own process.
fn isolated(name: &str) {
    run_in_own_group(&format!("control_runtime::production::server_tests::{name}"));
}

#[test]
fn a_handler_that_never_ends_does_not_hold_up_on_terminate() {
    isolated("blocked_handlers");
}

#[test]
#[ignore]
fn blocked_handlers() {
    for (index, topic) in HOLDING.into_iter().enumerate() {
        let (sender, hook) = channel();
        let sender = Mutex::new(sender);
        let provider = Provider::new(&format!("blocked{index}"), move |_| {
            sender.lock().unwrap().send(Instant::now()).unwrap();
            Ok(())
        });
        let caller = provider.caller();
        let lane = caller.send(topic, &caller.payload).unwrap();
        provider.started.recv_timeout(Duration::from_secs(3)).unwrap();
        let begun = Instant::now();
        provider.subsystem.terminate().unwrap();
        // Control kills a managed program 3 s after it asked it to end.
        let waited = hook.try_recv().unwrap() - begun;
        assert!(waited > Duration::from_millis(900) && waited < Duration::from_millis(1800), "{topic}: {waited:?}");
        assert!(begun.elapsed() < Duration::from_secs(4), "{topic}: {:?}", begun.elapsed());
        provider.release.store(true, Ordering::SeqCst);
        drop(lane);
    }
}

#[test]
fn a_subsystem_that_ends_refuses_requests_with_an_answer() {
    isolated("refusals");
}

#[test]
#[ignore]
fn refusals() {
    let caller = Arc::new(Mutex::new(None::<Caller>));
    let (answers, received) = channel();
    let (in_hook, answers) = (Arc::clone(&caller), Mutex::new(answers));
    let provider = Provider::new("refusals", move |_| {
        let caller = in_hook.lock().unwrap().clone().unwrap();
        for topic in ["echo", "procedure.call_typed/step", "procedure.call", "operation.start_typed/run", "operation.start"] {
            answers.lock().unwrap().send(caller.ask(topic)).unwrap();
        }
        Ok(())
    });
    *caller.lock().unwrap() = Some(provider.caller());
    let payload = provider.payload();
    assert_eq!(provider.caller().ask("echo").unwrap().0, 0);
    assert_eq!(provider.started.recv_timeout(Duration::from_secs(3)), Ok("echo"));
    // One Operation runs and one waits behind it; the second never starts.
    provider.caller().ask("operation.start_typed/work").unwrap();
    assert_eq!(provider.started.recv_timeout(Duration::from_secs(3)), Ok("operation"));
    let queued = provider.caller().ask("operation.start_typed/run").unwrap().1;
    let queued: JsonValue = serde_json::from_slice(&queued).unwrap();
    assert_eq!(queued["accepted"], true);
    // A running handler may finish, and its caller still gets the answer.
    let (asked, answered) = (provider.caller(), channel());
    let running = thread::spawn(move || answered.0.send(asked.ask("hold")).map(|()| answered.1.recv().unwrap()).unwrap());
    assert_eq!(provider.started.recv_timeout(Duration::from_secs(3)), Ok("control"));
    thread::scope(|scope| {
        let ending = scope.spawn(|| provider.subsystem.terminate());
        while !provider.subsystem.context().runtime.is_ending() {
            thread::yield_now();
        }
        // Before the hook, while it waits for the handlers.
        assert_eq!(provider.caller().ask("echo"), Ok((1, vec![])));
        thread::sleep(Duration::from_millis(100));
        provider.release.store(true, Ordering::SeqCst);
        ending.join().unwrap().unwrap();
    });
    assert_eq!(running.join().unwrap(), Ok((0, payload)));
    let refused = |fields: &str| Ok((0, serde_json::from_str::<JsonValue>(fields).unwrap()));
    let text = |answer: Result<(u16, Vec<u8>), String>| answer.map(|(status, bytes)| (status, String::from_utf8(bytes).unwrap()));
    let json = |answer: Result<(u16, Vec<u8>), String>| answer.map(|(status, bytes)| (status, serde_json::from_slice::<JsonValue>(&bytes).unwrap()));
    assert_eq!(text(received.try_recv().unwrap()), Ok((1, String::new())));
    assert_eq!(text(received.try_recv().unwrap()), Ok((1, "procedure server is not running".into())));
    assert_eq!(json(received.try_recv().unwrap()), refused(
        r#"{"request_id":"r","ok":false,"error_code":"unavailable","error_message":"procedure server is not running"}"#));
    let operation = r#"{"ok":false,"accepted":false,"error_code":"unavailable","error_message":"operation server is not running"}"#;
    assert_eq!(json(received.try_recv().unwrap()), refused(operation));
    let mut without_request = json(received.try_recv().unwrap()).unwrap();
    without_request.1.as_object_mut().unwrap().remove("request_id");
    assert_eq!(Ok(without_request), refused(operation));
    assert!(provider.started.try_recv().is_err(), "a handler started after the subsystem began to end");
    assert_eq!(provider.subsystem.context().state(), DeviceState::Ready);
}

#[test]
fn silent_connections_take_no_lane_and_are_closed() {
    isolated("silent_connections");
}

#[test]
#[ignore]
fn silent_connections() {
    let provider = Provider::new("silent", |_| Ok(()));
    // The fake Control allows 8 lanes.
    let mut silent: Vec<_> = (0..40).map(|_| UnixStream::connect(provider.endpoint()).unwrap()).collect();
    thread::sleep(Duration::from_millis(300));
    let lane = provider.caller().send("echo", b"first").unwrap();
    let begun = Instant::now();
    for stream in &mut silent {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    }
    assert!(begun.elapsed() < Duration::from_secs(4));
    // A connection whose request was accepted has no limit.
    thread::sleep(Duration::from_millis(500).max(Duration::from_millis(2300).saturating_sub(begun.elapsed())));
    let Lane(mut stream, memory, metrics) = lane;
    assert!(receive(&mut stream, &metrics).unwrap().is_some());
    let mut frame = Vec::new();
    append_header(&mut frame, KIND_HANDLER_REQ);
    append_string(&mut frame, "component.caller");
    append_string(&mut frame, "echo");
    append_i64(&mut frame, 124);
    append_f32(&mut frame, 1.0);
    append_f32(&mut frame, 1000.0);
    append_ticket(&mut frame, 1_000_000_000);
    append_lease(&mut frame, &memory, 5);
    send(&mut stream, &frame, None, &metrics).unwrap();
    assert!(receive(&mut stream, &metrics).unwrap().is_some());
}

#[test]
fn the_server_survives_a_moment_without_free_descriptors() {
    isolated("no_descriptors");
}

#[test]
#[ignore]
fn no_descriptors() {
    let provider = Provider::new("nofile", |_| Ok(()));
    let caller = provider.caller();
    assert_eq!(caller.ask("echo").unwrap().0, 0);
    // SAFETY: valid structures; only this process is concerned.
    let limit = unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &libc::rlimit { rlim_cur: 64, ..limit }), 0);
        limit
    };
    let mut files = Vec::new();
    let fill = |files: &mut Vec<_>| while let Ok(file) = std::fs::File::open("/dev/null") {
        files.push(file);
    };
    fill(&mut files);
    // Another thread may take the descriptor that becomes free.
    let waiting = loop {
        files.pop().expect("a free descriptor");
        if let Ok(stream) = UnixStream::connect(&caller.endpoint) {
            break stream;
        }
    };
    fill(&mut files);
    thread::sleep(Duration::from_millis(300));
    drop((files, waiting));
    // SAFETY: as above.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    assert_eq!(caller.ask("echo").unwrap().0, 0);
}
