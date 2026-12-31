//! How requests are answered: the same replies as the Python SDK, the timing
//! rules, and the events of every way an Operation ends.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use super::*;
use crate::fake_control::{provides, FakeControl, Offers, Scene, Script};
use crate::library::RequestEnvelope;
use crate::msg::core::common::primitive::v1::{Float32Vector, Int32Value, StringValue};
use crate::msg::core::common::result::v1::Result as Outcome;
use crate::msg::core::spatial::v1::Pose;
use crate::timing::ExecutionReport;
use crate::{Context, LatePolicy, Message, OperationCall, Running};

type Component = crate::role::Component;

/// An initialized subsystem that answers without a server.
struct Provider {
    subsystem: Running<Script>,
    control: FakeControl,
    _scene: Scene,
}

impl Provider {
    /// `endpoints` are those of the manifest.
    fn new(name: &str, endpoints: &str, initialize: impl Fn(&Context<Component>) -> Result<()> + Send + Sync + 'static) -> Self {
        Self::with_script(name, endpoints, |_| Script { initialize: Box::new(initialize), ..Script::default() })
    }

    fn with_script(name: &str, endpoints: &str, script: impl FnOnce(&Arc<Offers>) -> Script) -> Self {
        let scene = Scene::new(name);
        let control = scene.control();
        let subsystem = scene.subsystem("component.wire_fixture", &provides(endpoints), script(&control.offers));
        subsystem.initialize().unwrap();
        let provider = Self { subsystem, control, _scene: scene };
        for plane in Plane::ALL {
            provider.admit(plane, true);
        }
        provider
    }

    fn runtime(&self) -> &Arc<Runtime> {
        &self.subsystem.context().runtime
    }

    fn admit(&self, plane: Plane, admitted: bool) {
        self.runtime().servers.admission.set_open(plane, admitted);
    }

    fn encode<M: Message>(&self, message: &M) -> Vec<u8> {
        self.runtime().registry().unwrap().encode(message).unwrap()
    }

    fn decode<M: Message>(&self, payload: &[u8]) -> M {
        self.runtime().registry().unwrap().decode(payload).unwrap()
    }

    fn request(&self, topic: &str, payload: impl Into<Vec<u8>>) -> ControlResponse {
        self.runtime().dispatch(ControlRequest {
            sender: "component.caller".into(), manager_verified: false, topic: topic.into(), payload: payload.into(),
            timestamp_ns: 0, period_ms: 0.0, deadline_ms: 100.0,
        })
    }

    fn json(&self, topic: &str, payload: impl Into<Vec<u8>>) -> JsonValue {
        let response = self.request(topic, payload);
        assert_eq!(response.status, 0, "{topic}: {}", String::from_utf8_lossy(&response.payload));
        serde_json::from_slice(&response.payload).unwrap()
    }
}

/// The `wire` text of a golden Control fixture (sdk/testdata/wire).
fn wire(name: &str) -> Vec<u8> {
    fixture(name)["wire"].as_str().unwrap().as_bytes().to_vec()
}

fn fixture(name: &str) -> JsonValue {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/wire").join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `payload` in the envelope of a timed request.
fn timed(payload: &[u8], valid_until_sync_ns: i64) -> Vec<u8> {
    RequestEnvelope {
        request_id: 7, generated_at_sync_ns: 10, sent_at_sync_ns: 10, execute_at_sync_ns: 20, valid_until_sync_ns,
        max_lateness_ns: 5, priority: 3, late_policy: LatePolicy::Reject as u8,
    }.encode(payload).unwrap()
}

fn assert_fields(reply: &JsonValue, expected: JsonValue) {
    for (field, value) in expected.as_object().unwrap() {
        assert_eq!(&reply[field], value, "{field} of {reply}");
    }
}

#[test]
fn typed_procedures_answer_several_threads() {
    let provider = Provider::new("threads", "procedures: [next]", |ctx| {
        ctx.register_procedure("next", |call, request: Int32Value| {
            assert_eq!((call.name(), call.source_subsystem()), ("next", "component.caller"));
            assert!(is_handling() && call.source_authority().is_none() && call.timing().is_none());
            Ok(Int32Value { value: request.value + 1 })
        })
    });
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| for value in 0..25 {
                let response = provider.request("procedure.call_typed/next", provider.encode(&Int32Value { value }));
                assert_eq!(response.status, 0);
                assert_eq!(provider.decode::<Int32Value>(&response.payload).value, value + 1);
            });
        }
    });
    let reply = provider.json("procedure.call", r#"{"procedure":"next","request_id":"r","params":{"value":41}}"#);
    assert_eq!(reply, json!({"request_id": "r", "ok": true, "result": {"value": 42}}));
}

#[test]
fn a_failing_handler_answers_with_its_reason_and_the_next_request_is_served() {
    let provider = Provider::new("failing", "procedures: [servo]", |ctx| {
        ctx.register_procedure("servo", |_, request: Int32Value| -> Result<Int32Value> {
            match request.value {
                0 => Err(Error::refused("interlock", "servo fault")),
                1 => Err(Error::Runtime("bus is down".into())),
                2 => panic!("index out of range"),
                _ => Ok(request),
            }
        })
    });
    for (value, text, code, message) in [
        (0, "interlock: servo fault", "interlock", "servo fault"),
        (1, "bus is down", "execution_failed", "bus is down"),
        (2, "panicked: index out of range", "execution_failed", "panicked: index out of range"),
    ] {
        let response = provider.request("procedure.call_typed/servo", provider.encode(&Int32Value { value }));
        assert_eq!((response.status, String::from_utf8(response.payload).unwrap().as_str()), (1, text));
        let reply = provider.json("procedure.call", json!({"procedure": "servo", "params": {"value": value}}).to_string());
        assert_eq!(reply, json!({"request_id": "", "ok": false, "error_code": code, "error_message": message}));
    }
    assert_eq!(provider.request("procedure.call_typed/servo", provider.encode(&Int32Value { value: 3 })).status, 0);
    let response = provider.request("procedure.call_typed/servo", b"\xff".to_vec());
    assert_eq!(response.status, 1);
    assert!(String::from_utf8(response.payload).unwrap().contains("cannot decode msg.core.common.primitive.v1/Int32Value"));
}

/// The timing rule of an endpoint decides before its handler runs, for typed
/// and for JSON requests.
#[test]
fn the_timing_rule_is_applied_before_the_handler() {
    let (calls, runs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (seen, ran) = (Arc::clone(&calls), Arc::clone(&runs));
    let provider = Provider::new("timing", "procedures: [procedure_none, procedure_optional, procedure_required], \
        operations: [operation_none, operation_optional, operation_required]", move |ctx| {
        for rule in [TimingSupport::None, TimingSupport::Optional, TimingSupport::Required] {
            let (seen, started) = (Arc::clone(&seen), Arc::clone(&ran));
            ctx.register_procedure_with(&format!("procedure_{}", rule.as_str()), rule, move |call, request: Int32Value| {
                seen.fetch_add(1, Ordering::SeqCst);
                if let Some(timing) = call.timing() {
                    assert_eq!((timing.request_id, timing.priority, timing.late_policy), (7, 3, LatePolicy::Reject));
                }
                Ok(request)
            })?;
            ctx.register_operation_with(&format!("operation_{}", rule.as_str()), rule,
                move |call: &OperationCall<_, Int32Value>, request: Int32Value| {
                    assert_eq!(call.source_subsystem(), "component.caller");
                    started.fetch_add(1, Ordering::SeqCst);
                    Ok(request)
                })?;
        }
        Ok(())
    });
    let plain = provider.encode(&Int32Value { value: 7 });
    for rule in ["none", "optional", "required"] {
        for is_timed in [false, true] {
            let accepted = rule == "optional" || (rule == "required") == is_timed;
            let payload = if is_timed { timed(&plain, 0) } else { plain.clone() };
            let before = calls.load(Ordering::SeqCst);
            let response = provider.request(&format!("procedure.call_typed/procedure_{rule}"), payload.clone());
            assert_eq!((response.status == 0, calls.load(Ordering::SeqCst) - before), (accepted, usize::from(accepted)), "{rule} {is_timed}");
            if accepted {
                // A timed request gets the report of its execution with the answer.
                let content = match ExecutionReport::unwrap(&response.payload) {
                    Some((report, content)) => {
                        assert!(is_timed);
                        assert_eq!((report.final_status, report.scheduled_for_sync_ns, report.status_code), ("executed_late", 20, 0));
                        content
                    }
                    None => {
                        assert!(!is_timed);
                        response.payload
                    }
                };
                assert_eq!(provider.decode::<Int32Value>(&content).value, 7);
            }
            let before = runs.load(Ordering::SeqCst);
            let reply = provider.json(&format!("operation.start_typed/operation_{rule}"), payload);
            assert_eq!((&reply["ok"], &reply["accepted"]), (&json!(accepted), &json!(accepted)), "{rule} {is_timed}: {reply}");
            // The handler of an accepted Operation runs on another thread.
            assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
            assert_eq!(runs.load(Ordering::SeqCst) - before, usize::from(accepted), "{rule} {is_timed}");
        }
        let reply = provider.json("procedure.call",
            json!({"procedure": format!("procedure_{rule}"), "request_id": "id", "params": {"value": 7}}).to_string());
        assert_eq!(reply["ok"], rule != "required");
        let reply = provider.json("operation.start",
            json!({"operation": format!("operation_{rule}"), "request_id": "id", "params": {"value": 7}}).to_string());
        assert_eq!((&reply["ok"], &reply["request_id"]), (&json!(rule != "required"), &json!("id")));
        assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
    }
    assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
    let before = (calls.load(Ordering::SeqCst), runs.load(Ordering::SeqCst));
    let expired = provider.request("procedure.call_typed/procedure_optional", timed(&plain, 30));
    assert!(String::from_utf8(expired.payload).unwrap().contains("rejected an expired timed request"));
    // An unknown late policy is refused, never read as untimed content.
    for code in [3u8, 0xfe] {
        let mut forged = timed(&plain, 0);
        forged[6] = code;
        assert_eq!(provider.request("procedure.call_typed/procedure_optional", forged.clone()).status, 1);
        assert_eq!(provider.json("operation.start_typed/operation_optional", forged)["ok"], false);
    }
    assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
    assert_eq!((calls.load(Ordering::SeqCst), runs.load(Ordering::SeqCst)), before);
}

#[test]
fn requests_without_a_known_name_are_refused_like_in_python() {
    let provider = Provider::new("names", "procedures: [other]", |ctx| ctx.register_procedure("other", |_, request: Int32Value| Ok(request)));
    for payload in [r#"{"kind":"procedure_request","method":"read","request_id":"r1"}"#, r#"{"procedure":"  ","request_id":"r1"}"#] {
        assert_eq!(provider.json("procedure.call", payload), json!({"request_id": "r1", "ok": false,
            "error_code": "invalid_argument", "error_message": "missing procedure name"}));
    }
    for payload in [r#"{"action":"run","request_id":"r1"}"#, r#"{"operation":"","request_id":"r1"}"#] {
        assert_eq!(provider.json("operation.start", payload), json!({"request_id": "r1", "ok": false, "accepted": false,
            "error_code": "invalid_argument", "error_message": "missing operation name"}));
    }
    // Control's proxied requests name `echo` and `run`; neither exists here.
    assert_eq!(provider.json("procedure.call", wire("procedure-request.json")), json!({"request_id": "req-1", "ok": false,
        "error_code": "not_found", "error_message": "unknown procedure: echo"}));
    assert_eq!(provider.json("operation.start", wire("operation-start-request.json")), json!({"request_id": "req-2",
        "ok": false, "accepted": false, "error_code": "not_found", "error_message": "unknown operation: run"}));
    assert_eq!(provider.json("operation.start_typed/run", ""), json!({"ok": false, "accepted": false,
        "error_code": "not_found", "error_message": "unknown operation: run"}));
    let response = provider.request("procedure.call_typed/echo", "");
    assert_eq!((response.status, response.payload), (1, b"unknown typed procedure: echo".to_vec()));
    let response = provider.request("a_control_topic", "");
    assert_eq!((response.status, response.payload), (1, Vec::new()));
}

#[test]
fn a_stopped_server_refuses_its_kind_of_request_only() {
    let provider = Provider::new("admission", "procedures: [echo], operations: [run], controls: [cycle]", |ctx| {
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))?;
        ctx.register_operation("run", |_: &OperationCall<_, Int32Value>, request: Int32Value| Ok(request))?;
        ctx.register_control_endpoint("cycle", |_, request: Int32Value| Ok(request))
    });
    let payload = provider.encode(&Int32Value { value: 1 });
    provider.runtime().stop_server(Plane::Procedure).unwrap();
    let response = provider.request("procedure.call_typed/echo", payload.clone());
    assert_eq!((response.status, response.payload), (1, b"procedure server is not running".to_vec()));
    assert_eq!(provider.json("procedure.call", r#"{"procedure":"echo","request_id":"r"}"#), json!({"request_id": "r",
        "ok": false, "error_code": "unavailable", "error_message": "procedure server is not running"}));
    assert_eq!(provider.json("operation.start_typed/run", payload.clone())["accepted"], true);
    provider.runtime().stop_server(Plane::Operation).unwrap();
    assert_eq!(provider.json("operation.start_typed/run", payload.clone()), json!({"ok": false, "accepted": false,
        "error_code": "unavailable", "error_message": "operation server is not running"}));
    assert_eq!(provider.request("cycle", payload.clone()).status, 0);
    provider.runtime().stop_server(Plane::Control).unwrap();
    assert_eq!(provider.request("cycle", payload).status, 1);
}

#[test]
fn raw_control_endpoints_get_the_bytes_as_they_arrived() {
    let provider = Provider::new("raw", "controls: [exchange]", |ctx| {
        ctx.register_raw_control_endpoint("exchange", |call, payload| {
            assert_eq!(call.deadline(), Duration::from_millis(100));
            Ok((7, payload.iter().rev().copied().collect()))
        })
    });
    let envelope = timed(b"abc", 0);
    let response = provider.request("exchange", envelope.clone());
    assert_eq!(response.status, 7);
    assert!(response.payload.iter().rev().eq(envelope.iter()));
}

/// The bytes of a raw Procedure are messages of the dictionary, so JSON
/// callers and timed requests work as for a typed one.
#[test]
fn raw_procedures_answer_every_kind_of_caller() {
    let provider = Provider::new("rawprocedure", "procedures: [echo]", |ctx| {
        ctx.register_raw_procedure("echo", Int32Value::REF, Int32Value::REF, |call, payload| {
            assert_eq!(call.name(), "echo");
            Ok(payload.to_vec())
        })
    });
    let payload = provider.encode(&Int32Value { value: 9 });
    let response = provider.request("procedure.call_typed/echo", payload.clone());
    assert_eq!((response.status, response.payload), (0, payload));
    let reply = provider.json("procedure.call", r#"{"procedure":"echo","request_id":"r","params":{"value":9}}"#);
    assert_eq!(reply["result"], json!({"value": 9}));
}

/// The identity that Control proves reaches the handler, and only over a
/// connection of Control.
#[test]
fn a_control_handler_gets_the_proven_caller() {
    let provider = Provider::new("caller", "controls: [cycle]", |ctx| {
        ctx.register_control_endpoint("cycle", |call, _: Int32Value| {
            let authority = call.source_authority().ok_or_else(|| Error::refused("unproven", "no authority"))?;
            Ok(StringValue { value: format!("{} {}", call.source_subsystem(), authority.source_session) })
        })
    });
    let fields = ["peer", "epoch", "source_session", "source_registration", "source_reference", "target", "target_session",
        "target_registration", "interface", "binding_revision"];
    let mut context: serde_json::Map<_, _> = fields.iter().map(|field| (field.to_string(), json!(field))).collect();
    context.insert("source".into(), json!("component.odometry"));
    context.insert("topic".into(), json!("cycle"));
    let request = |sender: String, manager_verified: bool| provider.runtime().dispatch(ControlRequest {
        sender, manager_verified, topic: "cycle".into(), payload: provider.encode(&Int32Value { value: 1 }),
        timestamp_ns: 0, period_ms: 10.0, deadline_ms: 100.0,
    });
    let sender = format!("__r2kernel_authority_v1__:{}", JsonValue::Object(context));
    let response = request(sender.clone(), true);
    assert_eq!(provider.decode::<StringValue>(&response.payload).value, "component.odometry source_session");
    assert_eq!(request(sender, false).status, 1);
    assert_eq!(request("component.odometry".into(), true).payload, b"unproven: no authority");
}

/// Collects the events that the provider publishes.
fn observe(provider: &Provider) -> Receiver<(String, Vec<u8>)> {
    let (events, received) = channel();
    *provider.runtime().operations.observer.lock().unwrap() = Some(events);
    received
}

/// Every way an Operation can end publishes the events of a Python provider
/// (sdk/testdata/wire/operation-event-sequences.json).
#[test]
fn operations_publish_the_events_of_the_shared_sequences() {
    let sequences = fixture("operation-event-sequences.json");
    let scenarios = sequences["scenarios"].as_object().unwrap();
    assert_eq!(scenarios.len(), 11);
    // The handler takes its script and the point where it is held.
    let script: Arc<Mutex<String>> = Arc::default();
    let (held, holding) = channel::<()>();
    let (release, released) = channel::<()>();
    let (step, held, released) = (Arc::clone(&script), Mutex::new(held), Mutex::new(released));
    let hold = Arc::new(move || {
        held.lock().unwrap().send(()).unwrap();
        released.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let provider = Provider::new("sequences", "operations: [move_to_pose]", move |ctx| {
        let (step, hold) = (Arc::clone(&step), Arc::clone(&hold));
        ctx.register_operation("move_to_pose", move |call: &OperationCall<_, Pose, Float32Vector>, _: Int32Value| {
            let scenario = step.lock().unwrap().clone();
            let result = call.context().runtime.registry()?.decode_json::<Outcome>(&json!({"status": "reached", "success": true}))?;
            let feedback = call.context().runtime.registry()?.decode_json::<Pose>(&json!({
                "position": {"x": 1.0, "y": 2.5, "z": -0.25}, "orientation": {"x": 0.0, "y": 0.0, "z": 0.5, "w": 1.0}}))?;
            let state = Float32Vector { values: vec![0.25, -1.5, 3.0] };
            match scenario.as_str() {
                "returns" => {
                    call.publish_feedback(&feedback)?;
                    call.publish_state_with("approaching", &state)?;
                }
                "raises" => {
                    call.publish_feedback(&feedback)?;
                    return Err(Error::Runtime("no path".into()));
                }
                "fails_with_payload" => call.fail_with("blocked", "blocked", &result)?,
                "cancel_request" | "stop_operation_server" => {
                    call.publish_state_with("approaching", &state)?;
                    hold();
                    while !call.is_cancel_requested() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    call.publish_state("still_running")?;
                }
                "terminal_state_then_raises" => {
                    call.publish_state("canceled")?;
                    return Err(Error::Runtime("ignored".into()));
                }
                "terminal_state_then_returns" => call.publish_state("failed")?,
                held => {
                    call.publish_state(held.split('_').nth(1).unwrap())?;
                    hold();
                }
            }
            Ok(result)
        })
    });
    for (name, scenario) in scenarios {
        let events = observe(&provider);
        *script.lock().unwrap() = name.clone();
        provider.admit(Plane::Operation, true);
        let reply = provider.json("operation.start_typed/move_to_pose", provider.encode(&Int32Value { value: 0 }));
        assert_eq!(reply["state"], scenario["start_reply_state"], "{name}");
        let id = reply["operation_id"].as_str().unwrap().to_string();
        assert_eq!(id.len(), 32);
        let ask = |topic: &str| provider.json(topic, json!({"operation_id": id}).to_string());
        if name.contains("cancel_request") || name.contains("stop_operation_server") {
            holding.recv_timeout(Duration::from_secs(5)).unwrap();
            let is_running = !name.starts_with("terminal_");
            if is_running {
                release.send(()).unwrap();
            }
            if name.contains("stop_operation_server") {
                provider.runtime().stop_server(Plane::Operation).unwrap();
            } else {
                assert_eq!(ask("operation.cancel")["cancel_requested"], is_running, "{name}");
            }
            if !is_running {
                let query = ask("operation.query");
                assert_eq!(query["cancel_requested"], false, "{name}");
                assert_eq!(query["state"], scenario["final_state"], "{name}");
                release.send(()).unwrap();
            }
        }
        let expected = scenario["events"].as_array().unwrap();
        let published: Vec<JsonValue> = expected.iter().map(|_| {
            let (topic, bytes) = events.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|_| panic!("{name}: an event is missing"));
            let event = crate::operation_event::OperationEvent::decode(&bytes).unwrap();
            assert_eq!(topic, event.kind.topic("component.wire_fixture", "move_to_pose"));
            assert_eq!(event.operation_id, id, "{name}");
            let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
            let names: Vec<&str> = ["PAYLOAD", "JSON", "TYPED", "CANCEL_REQUESTED", "STATE"].into_iter().enumerate()
                .filter(|(bit, _)| flags & (1 << bit) != 0).map(|(_, name)| name).collect();
            let length = u32::from_le_bytes(bytes[26..30].try_into().unwrap()) as usize;
            json!({"flag_names": names, "kind": event.kind.as_str(), "payload_type": event.payload_type,
                "payload_hex": crate::hex::encode(&bytes[bytes.len() - length..]), "state": event.state.unwrap_or_default()})
        }).collect();
        assert_eq!(&published, expected, "{name}");
        // The worker is done when the next Operation could run.
        provider.runtime().wait_for_operations(Duration::from_secs(5));
        let query = ask("operation.query");
        assert_eq!(query["state"], scenario["final_state"], "{name}");
        assert_eq!(query["cancel_requested"], scenario["cancel_requested"], "{name}");
        assert_eq!(query.get("result").is_some(), scenario["result_stored"] == true, "{name}");
        assert!(events.try_recv().is_err(), "{name}: another event");
        if name == "fails_with_payload" {
            assert_fields(&query, json!({"error_code": "blocked", "error_message": "blocked", "feedback_count": 0,
                "timed": false, "operation": "move_to_pose", "ok": true}));
            assert_eq!(query["result"]["status"], "reached");
        }
        if name == "raises" {
            assert_fields(&query, json!({"error_code": "execution_failed", "error_message": "no path", "feedback_count": 1}));
        }
    }
}

#[test]
fn queries_and_cancel_requests_answer_like_python() {
    let (started, running) = channel::<()>();
    let started = Mutex::new(started);
    let started = Arc::new(started);
    let provider = Provider::new("query", "operations: [run]", move |ctx| {
        let started = Arc::clone(&started);
        ctx.register_operation("run", move |call: &OperationCall<_, Int32Value>, request: Int32Value| {
            started.lock().unwrap().send(()).unwrap();
            while !call.is_cancel_requested() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if request.value == 0 { Err(call.canceled()) } else { Ok(request) }
        })
    });
    assert_eq!(provider.json("operation.query", wire("operation-query-request.json")), json!({"request_id": "req-4",
        "ok": false, "error_code": "not_found", "error_message": "unknown operation: op-1"}));
    for topic in ["operation.query", "operation.cancel"] {
        assert_eq!(provider.json(topic, r#"{"request_id":"q"}"#), json!({"request_id": "q", "ok": false,
            "error_code": "invalid_argument", "error_message": "missing operation_id"}));
    }
    let start = |value: i32| {
        let reply = provider.json("operation.start", json!({"operation": "run", "request_id": "s", "params": {"value": value}}).to_string());
        assert_eq!(reply["request_id"], "s");
        reply["operation_id"].as_str().unwrap().to_string()
    };
    let (first, second) = (start(0), start(1));
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    let query = |id: &str| provider.json("operation.query_typed", provider.encode(&StringValue { value: id.into() }));
    assert_fields(&query(&first), json!({"request_id": "", "ok": true, "state": "running", "operation": "run"}));
    assert_fields(&query(&second), json!({"state": "queued", "cancel_requested": false}));
    // An Operation that was canceled before it ran never runs.
    let cancel = |id: &str| provider.json("operation.cancel_typed", provider.encode(&StringValue { value: id.into() }));
    assert_eq!(cancel(&second), json!({"request_id": "", "ok": true, "operation_id": second, "state": "queued", "cancel_requested": true}));
    cancel(&first);
    assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
    let ended = query(&first);
    assert_eq!((&ended["state"], ended.get("error_code"), ended.get("result")), (&json!("canceled"), None, None));
    assert_eq!(query(&second)["state"], "canceled");
    assert!(running.try_recv().is_err(), "a canceled Operation ran");
}

/// The handler ends the moment it sees the cancel request. The request is
/// published first all the same.
#[test]
fn the_cancel_request_is_published_before_the_end_it_causes() {
    let provider = Provider::new("cancelorder", "operations: [run]", |ctx| {
        ctx.register_operation("run", |call: &OperationCall<_, Int32Value>, request: Int32Value| {
            while !call.is_cancel_requested() {
                std::hint::spin_loop();
            }
            Ok(request)
        })
    });
    let events = observe(&provider);
    for round in 0..200 {
        let reply = provider.json("operation.start_typed/run", provider.encode(&Int32Value { value: round }));
        let id = reply["operation_id"].as_str().unwrap();
        while provider.runtime().describe_operation(id).unwrap()["state"] == "queued" {
            std::thread::yield_now();
        }
        provider.json("operation.cancel", json!({"operation_id": id}).to_string());
        let states: Vec<_> = (0..3).map(|_| {
            let (_, bytes) = events.recv_timeout(Duration::from_secs(5)).unwrap();
            let event = crate::operation_event::OperationEvent::decode(&bytes).unwrap();
            assert_eq!(event.operation_id, id);
            event.state.unwrap_or_else(|| event.kind.as_str().to_string())
        }).collect();
        assert_eq!(states, ["cancel_requested", "canceled", "result"], "{round}");
    }
}

/// Waits until a request asks Control for the event topics of an Operation.
fn wait_for_topic_request(provider: &Provider) {
    let started = Instant::now();
    while provider.runtime().operations.published.try_lock().is_ok() {
        assert!(started.elapsed() < Duration::from_secs(5), "no topic is requested");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// `on_terminate` makes the outputs safe, and Control kills a managed program
/// 3 s after it asked it to end. Nothing before the hook may need an answer of
/// Control: not the cancel requests, and not an Operation that just arrives.
#[test]
fn on_terminate_does_not_wait_for_a_control_that_hangs() {
    let (started, running) = channel::<i32>();
    let (hook, hooked) = channel::<Instant>();
    let (started, hook) = (Arc::new(Mutex::new(started)), Mutex::new(hook));
    let provider = Provider::with_script("hanging-control", "operations: [hang, other, late]", |offers| {
        let (control, released) = (Arc::clone(offers), Arc::new(AtomicBool::new(false)));
        let release = Arc::clone(&released);
        Script {
            initialize: Box::new(move |ctx| {
                for name in ["hang", "other", "late"] {
                    let (started, released) = (Arc::clone(&started), Arc::clone(&released));
                    ctx.register_operation(name, move |_: &OperationCall<_, Int32Value>, request: Int32Value| {
                        started.lock().unwrap().send(request.value).unwrap();
                        // Ignores the cancel request.
                        while !released.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Ok(request)
                    })?;
                }
                Ok(())
            }),
            terminate: Box::new(move |_| {
                hook.lock().unwrap().send(Instant::now()).unwrap();
                release.store(true, Ordering::SeqCst);
                control.is_frozen.store(false, Ordering::SeqCst);
                Ok(())
            }),
            ..Script::default()
        }
    });
    let events = observe(&provider);
    let payload = |value| provider.encode(&Int32Value { value });
    for (value, name) in ["hang", "hang", "other", "hang"].into_iter().enumerate() {
        let reply = provider.json(&format!("operation.start_typed/{name}"), payload(value as i32));
        assert_eq!(reply["accepted"], true, "{reply}");
    }
    assert_eq!(running.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    provider.control.offers.is_frozen.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let late = scope.spawn(|| provider.json("operation.start_typed/late", payload(9)));
        wait_for_topic_request(&provider);
        let began = Instant::now();
        provider.subsystem.terminate().unwrap();
        let waited = hooked.recv_timeout(Duration::from_secs(1)).unwrap() - began;
        assert!(waited < Duration::from_millis(2500), "on_terminate began after {waited:?}");
        assert_eq!(late.join().unwrap()["accepted"], false);
    });
    // The observers of the three that waited and of the one that ran learn it.
    let canceled = events.try_iter().filter(|(_, bytes)| {
        crate::operation_event::OperationEvent::decode(bytes).unwrap().state.as_deref() == Some("cancel_requested")
    });
    assert_eq!(canceled.count(), 4);
    assert!(running.try_recv().is_err(), "an Operation started while the subsystem ended");
}

/// The server may stop while Control still allocates the topics of the first
/// Operation. That Operation is refused, because nobody would cancel it.
#[test]
fn an_operation_that_arrives_too_late_is_refused() {
    let runs = Arc::new(AtomicUsize::new(0));
    let ran = Arc::clone(&runs);
    let provider = Provider::new("late-operation", "operations: [run]", move |ctx| {
        let ran = Arc::clone(&ran);
        ctx.register_operation("run", move |_: &OperationCall<_, Int32Value>, request: Int32Value| {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(request)
        })
    });
    let start = || provider.json("operation.start", r#"{"operation":"run","request_id":"r","params":{"value":1}}"#);
    provider.control.offers.is_frozen.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        let late = scope.spawn(start);
        wait_for_topic_request(&provider);
        let began = Instant::now();
        provider.runtime().stop_server(Plane::Operation).unwrap();
        assert!(began.elapsed() < Duration::from_secs(1));
        provider.control.offers.is_frozen.store(false, Ordering::SeqCst);
        assert_eq!(late.join().unwrap(), json!({"request_id": "r", "ok": false, "accepted": false,
            "error_code": "unavailable", "error_message": "operation server is not running"}));
    });
    provider.admit(Plane::Operation, true);
    assert_eq!(start()["accepted"], true);
    assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// Without its event topics nobody could follow an Operation, so it is refused
/// as in the C++ SDK, before its handler starts.
#[test]
fn an_operation_without_event_topics_is_refused() {
    let provider = Provider::new("no-topics", "operations: [run]", |ctx| {
        ctx.register_operation("run", |_: &OperationCall<_, Int32Value>, request: Int32Value| Ok(request))
    });
    let start = || provider.json("operation.start", r#"{"operation":"run","params":{"value":1}}"#);
    provider.control.offers.replies.lock().unwrap().insert("request_publish_slots",
        json!({"status": "error", "error": "no available slots"}));
    let reply = start();
    assert_eq!((&reply["accepted"], &reply["error_code"]), (&json!(false), &json!("resource_exhausted")), "{reply}");
    assert!(reply["error_message"].as_str().unwrap().contains("no available slots"), "{reply}");
    provider.control.offers.replies.lock().unwrap().clear();
    assert_eq!(start()["accepted"], true);
    assert!(provider.runtime().wait_for_operations(Duration::from_secs(5)));
}
