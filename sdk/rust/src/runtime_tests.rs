//! A whole subsystem against a fake Control: registration, status, recovery
//! after a Control restart, and the lifecycle around the author's code.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::control_registration::{RETRY_MAX, STATUS_PERIOD};
use crate::fake_control::{run_in_own_group, Scene, Script};
use crate::library::{EventReader, NamedLock, SharedPool};
use crate::msg::core::common::primitive::v1::{Int32Value, StringValue};
use crate::{Context, DeviceState, Error, Event, EventBuffer, FrameTransform, Message, Running, Subsystem, Target};

/// Upkeep notices the loss within one period and registers again within the backoff bound.
const RECOVERY_BOUND: Duration = Duration::from_secs(9);
const INT32: &str = Int32Value::REF;

fn reserved_name_refusal() -> JsonValue {
    json!({"status":"error", "error_code":"reserved_name", "retryable":false,
           "error":"subsystem name is reserved for a backend-owned transport participant"})
}

fn retry_refusal(reason: &str) -> JsonValue {
    json!({"status":"error","error":format!("subsystem registration refused ({reason})"), "reason":reason})
}

fn report<R: crate::role::Role>(values: Sender<i32>) -> impl Fn(&Context<R>, Event<Int32Value>) -> crate::Result<()> + Send + Sync {
    let values = Mutex::new(values);
    move |_, event| {
        let _ = values.lock().unwrap().send(event.message.value);
        Ok(())
    }
}

#[test]
fn the_status_tells_control_what_the_subsystem_does() {
    let scene = Scene::new("status");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.status", "publishes: [counter], procedures: [echo], controls: [cycle]", |ctx| {
        ctx.register_event_publish_sized::<Int32Value>("counter", 64)?;
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))?;
        ctx.register_control_endpoint("cycle", |_, request: Int32Value| Ok(request))
    });
    subsystem.initialize().unwrap();
    assert_eq!(subsystem.context().state(), DeviceState::Ready);
    let statuses = control.statuses();
    let states: Vec<&str> = statuses.iter().map(|status| status["lifecycle"].as_str().unwrap()).collect();
    assert_eq!(states, ["Registering", "Registering", "Ready"]);
    // The first registration has no endpoints yet; the second has its messages.
    assert_eq!(statuses[0]["codec_metadata"], json!({}));
    assert_eq!(statuses[1]["codec_metadata"][INT32]["fingerprint"], Int32Value::FINGERPRINT);
    assert_eq!(statuses[1]["codec_context_available"], false);
    let ready = &statuses[2];
    assert_eq!(ready["codec_context_available"], true);
    assert_eq!(ready["publishing"], json!([["counter", INT32]]));
    assert_eq!((&ready["controls"], &ready["procedures"], &ready["operations"]), (&json!(["cycle"]), &json!(["echo"]), &json!([])));
    assert_eq!(ready["procedure_contracts"]["echo"],
        json!({"request_type": INT32, "response_type": INT32, "timing_support": "none"}));
    assert_eq!(ready["control_port"], JsonValue::Null);
    assert_eq!(ready["pid"], std::process::id());
    let registration = &control.requests()[0];
    let endpoint = std::path::PathBuf::from(registration["notify_endpoint"].as_str().unwrap());
    assert!(endpoint.exists());
    subsystem.terminate().unwrap();
    let down = control.wait_for(0, "inform_subsystem_down", Duration::from_secs(1));
    assert_eq!(down.last().unwrap()["notify_endpoint"], registration["notify_endpoint"]);
    assert!(!endpoint.exists());
    assert!(subsystem.initialize().is_err(), "a terminated subsystem started again");
}

#[test]
fn control_reserves_the_buffer_that_the_author_asked_for() {
    let scene = Scene::new("buffer");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.buffer", "publishes: [deep, small]", |ctx| {
        ctx.register_event_publish_sized::<Int32Value>("deep", EventBuffer::new(64).queue_depth(200))?;
        ctx.register_event_publish_sized::<Int32Value>("small", 64)
    });
    subsystem.initialize().unwrap();
    let requests = control.requests();
    let buffer = |topic: &str| {
        let request = requests.iter().find(|request| request["cmd"] == "request_publish_slots" && request["topic"] == topic).unwrap();
        (request["size"].as_u64().unwrap(), request["queue_depth"].as_u64().unwrap())
    };
    assert_eq!((buffer("deep"), buffer("small")), ((64, 200), (64, 64)));
    subsystem.terminate().unwrap();
}

/// Control refuses the messages of a subsystem: the subsystem stays visible as
/// Error without codecs, and can be initialized again.
#[test]
fn a_refused_status_discards_the_codecs_and_allows_another_attempt() {
    let scene = Scene::new("refused");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.refused", "publishes: [counter]", |ctx| ctx.register_event_publish_sized::<Int32Value>("counter", 64));
    for attempt in 0..2 {
        control.offers.codec_status_refusals.lock().unwrap().push_back(json!({"res":"error","error":"fixture rejection"}));
        let error = subsystem.initialize().unwrap_err().to_string();
        assert!(error.contains("Codec identity publication failed") && error.contains("fixture rejection"), "{error}");
        assert_eq!(subsystem.context().state(), DeviceState::Error, "{attempt}");
        let last = control.statuses().pop().unwrap();
        assert_eq!((&last["lifecycle"], &last["codec_metadata"]), (&json!("Error"), &json!({})));
        assert_eq!(last["codec_context_available"], false);
        assert!(subsystem.context().publish_event("counter", &Int32Value { value: 1 }).is_err());
        assert!(subsystem.start().is_err());
    }
    assert_eq!(control.count("register_subsystem"), 1, "the registration survives a failed initialization");
    assert_eq!(control.count("request_publish_slots"), 0);
    subsystem.initialize().unwrap();
    subsystem.context().publish_event("counter", &Int32Value { value: 1 }).unwrap();
}

/// Each attempt declares its endpoints anew, whatever the last one left.
#[test]
fn a_second_initialization_declares_only_its_own_endpoints() {
    let scene = Scene::new("again");
    let control = scene.control();
    let attempts = AtomicUsize::new(0);
    let subsystem = scene.component("qa.rust.again", "publishes: [counter], procedures: [echo]", move |ctx| {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))?;
        match attempt {
            1 => ctx.register_event_publish_sized::<Int32Value>("counter", 64)?,
            _ => ctx.register_event_publish_sized::<StringValue>("counter", 64)?,
        }
        if attempt == 0 { Err(Error::refused("not_yet", "warming up")) } else { Ok(()) }
    });
    assert_eq!(subsystem.initialize().unwrap_err().code(), Some("not_yet"));
    for type_name in [INT32, StringValue::REF] {
        subsystem.initialize().unwrap();
        let status = control.statuses().pop().unwrap();
        assert_eq!(status["publishing"], json!([["counter", type_name]]));
        assert_eq!(status["procedures"], json!(["echo"]));
        assert_eq!(subsystem.context().publish_event("counter", &Int32Value { value: 1 }).is_ok(), type_name == INT32);
    }
    assert_eq!(control.count("register_subsystem"), 1);
}

/// Resources of the subsystem depend on the identity that Control accepted, so
/// a later failure repeats it.
#[test]
fn a_failure_after_the_acknowledgement_keeps_the_acknowledged_identity() {
    let scene = Scene::new("retired");
    let control = scene.control();
    *control.offers.pool.lock().unwrap() = format!("{}-missing", scene.pool_name);
    let subsystem = scene.component("qa.rust.retired", "publishes: [counter]", |ctx| ctx.register_event_publish_sized::<Int32Value>("counter", 64));
    assert!(subsystem.initialize().is_err(), "the Event pool does not exist");
    let statuses = control.statuses();
    let acknowledged = statuses.iter().find(|status| status["codec_metadata"] != json!({})).unwrap();
    let last = statuses.last().unwrap();
    assert_eq!(last["lifecycle"], "Error");
    assert_eq!(last["codec_context_available"], false);
    for field in ["publishing", "subscribing", "codec_metadata", "contract_codecs"] {
        assert_eq!(last[field], acknowledged[field], "{field}");
    }
}

#[test]
fn a_subsystem_registers_again_with_its_identity_and_endpoints_after_control_restarted() {
    let scene = Scene::new("rereg");
    let mut control = scene.control();
    let subsystem = scene.component("qa.rust.rereg", "publishes: [qa.rust.pub], subscribes: [qa.rust.sub]", |ctx| {
        ctx.register_event_publish_sized::<Int32Value>("qa.rust.pub", 64)?;
        ctx.register_event_subscribe_sized("qa.rust.sub", 64, |_, _: Event<Int32Value>| Ok(()))
    });
    subsystem.initialize().unwrap();
    subsystem.start().unwrap();
    let first = control.requests()[0].clone();
    assert_eq!(first["cmd"], "register_subsystem");
    control.stop();
    let down = Instant::now();
    while down.elapsed() < Duration::from_millis(2500) {
        // Control is down: publishing goes on; the failed status is logged.
        subsystem.context().publish_event("qa.rust.pub", &Int32Value { value: 0 }).unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    let mark = control.requests().len();
    let restarted = Instant::now();
    control.start();
    let after = control.wait_for(mark, "register_subscription", RECOVERY_BOUND);
    let commands: Vec<&str> = after.iter().map(|request| request["cmd"].as_str().unwrap()).collect();
    let position = |command: &str, from: usize| from + commands[from..].iter().position(|known| *known == command)
        .unwrap_or_else(|| panic!("no {command} after the restart: {commands:?}"));
    let registered = position("register_subsystem", 0);
    for key in ["session_id", "pid", "lease_id", "notify_endpoint"] {
        assert_eq!(after[registered][key], first[key], "{key}");
    }
    let status = position("update_subsystem_status", registered);
    let (published, subscribed) = (position("request_publish_slots", 0), position("register_subscription", 0));
    assert!(status < published && published < subscribed, "{commands:?}");
    assert_eq!(after[status]["param"]["session_id"], first["session_id"]);
    assert_eq!(after[published]["topic"], "qa.rust.pub");
    assert_eq!(after[published]["session_id"], first["session_id"]);
    assert_eq!(after[subscribed]["topic"], "qa.rust.sub");
    assert!(restarted.elapsed() <= RETRY_MAX + STATUS_PERIOD + Duration::from_secs(1), "{:?}", restarted.elapsed());
}

#[test]
fn publishing_does_not_wait_for_a_slow_status_reply() {
    let scene = Scene::new("slow");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.slow", "publishes: [qa.rust.slow]", |ctx| ctx.register_event_publish_sized::<Int32Value>("qa.rust.slow", 64));
    subsystem.initialize().unwrap();
    // Status replies slower than their 1 s limit, as when Control is stalled.
    control.offers.status_delay_ms.store(1500, Ordering::SeqCst);
    let before = control.statuses().len();
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    while started.elapsed() < STATUS_PERIOD * 3 {
        let call = Instant::now();
        subsystem.context().publish_event("qa.rust.slow", &Int32Value { value: 1 }).unwrap();
        slowest = slowest.max(call.elapsed());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(control.statuses().len() > before, "the upkeep kept sending status updates");
    assert!(slowest < Duration::from_millis(250), "publishing waited {slowest:?} for the upkeep");
    control.offers.status_delay_ms.store(0, Ordering::SeqCst);
}

#[test]
fn a_subscriber_follows_the_slot_that_a_restarted_control_offers() {
    let scene = Scene::new("moved");
    let lock = format!("/r2k-rust-moved-lock-{}", std::process::id());
    let waker = NamedLock::ensure(&lock).unwrap();
    let mut control = scene.control();
    *control.offers.publisher.lock().unwrap() = Some((2, lock.clone()));
    let (values, received) = channel();
    let handler = Arc::new(report(values));
    let subsystem = scene.component("qa.rust.moved", "subscribes: [qa.rust.moved]", move |ctx| {
        let handler = Arc::clone(&handler);
        ctx.register_event_subscribe_sized("qa.rust.moved", 64, move |ctx, event| handler(ctx, event))
    });
    subsystem.initialize().unwrap();
    subsystem.start().unwrap();
    *control.offers.publisher.lock().unwrap() = Some((5, lock.clone()));
    let mark = control.restart_after(STATUS_PERIOD + Duration::from_millis(200));
    let after = control.wait_for(mark, "register_subscription", RECOVERY_BOUND);
    assert!(after.iter().any(|request| request["cmd"] == "register_subscription"), "no restored subscription");
    let mut writer = SharedPool::open(&scene.pool_name, 4096, 8).unwrap();
    let message = subsystem.context().runtime.registry().unwrap().encode(&Int32Value { value: 7 }).unwrap();
    // A restored subscription starts at the latest Event: publish until the
    // upkeep has applied the new slot.
    let value = (0..20u64).find_map(|generation| {
        writer.publish(5, &message, generation, generation as i64 + 1, 1).unwrap();
        waker.post().unwrap();
        received.recv_timeout(Duration::from_millis(100)).ok()
    });
    drop(subsystem);
    let _ = NamedLock::unlink(&lock);
    assert_eq!(value, Some(7), "the subscriber did not follow the publisher's new slot");
}

/// A new subscriber already waits on its lock, but the publisher does not know
/// it yet. The Event between them must not wait for the next one.
#[test]
fn a_publisher_wakes_the_new_lock_of_a_subscriber_for_an_event_that_it_has_not_announced() {
    let scene = Scene::new("newlock");
    let locks = ["a", "b"].map(|name| format!("/r2k-rust-newlock-{name}-{}", std::process::id()));
    let _locks = locks.each_ref().map(|name| NamedLock::ensure(name).unwrap());
    let mut control = scene.control();
    let offer = |control: &crate::fake_control::FakeControl, lock: &str| {
        control.offers.replies.lock().unwrap().insert("request_publish_slots", json!({"res":"ok",
            "publish_slot_index":2, "queue_depth":4, "entry_slot_count":1,
            "subscribers":[{"subscriber":"qa.reader", "lock_name":lock}]}));
    };
    offer(&control, &locks[0]);
    let subsystem = scene.component("qa.rust.newlock", "publishes: [counter]", |ctx| {
        ctx.register_event_publish_sized::<Int32Value>("counter", 64)
    });
    subsystem.initialize().unwrap();
    subsystem.start().unwrap();
    let reader = EventReader::create(&scene.pool_name, 4096, 8).unwrap();
    let publish = |value| subsystem.context().publish_event("counter", &Int32Value { value }).unwrap();
    let count_received = |reader: &EventReader| std::iter::from_fn(|| reader.recv(200).unwrap()).count();
    reader.subscribe("counter", "qa.rust.newlock", 2, 4, 1, &locks[0], true).unwrap();
    publish(1);
    assert_eq!(count_received(&reader), 1);
    let reader = EventReader::create(&scene.pool_name, 4096, 8).unwrap();
    reader.subscribe("counter", "qa.rust.newlock", 2, 4, 1, &locks[1], false).unwrap();
    publish(2);
    assert_eq!(count_received(&reader), 0, "nobody announced the Event on the new lock");
    offer(&control, &locks[1]);
    let mark = control.restart_after(Duration::ZERO);
    control.wait_for(mark, "request_publish_slots", RECOVERY_BOUND);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(count_received(&reader), 1);
    publish(3);
    assert_eq!(count_received(&reader), 1);
    drop(subsystem);
    for lock in &locks {
        let _ = NamedLock::unlink(lock);
    }
}

#[test]
fn a_first_registration_retries_only_the_refusals_that_ask_for_it() {
    let scene = Scene::new("firstretry");
    let control = scene.control();
    control.offers.registration_refusals.lock().unwrap()
        .extend([retry_refusal("registration_gate_busy"), retry_refusal("registration_cleanup_pending")]);
    let subsystem = scene.component("qa.rust.firstretry", "", |_| Ok(()));
    subsystem.initialize().expect("the registration was not retried");
    assert_eq!(control.count("register_subsystem"), 3);
    control.offers.registration_refusals.lock().unwrap().push_back(retry_refusal("registration_rejected_for_test"));
    let refused = scene.component("qa.rust.firstrefused", "", |_| Ok(()));
    let error = refused.initialize().expect_err("another refusal must fail the start").to_string();
    assert!(error.contains("registration_rejected_for_test"), "{error}");
    assert_eq!(control.count("register_subsystem"), 4, "another refusal was retried");
    // Nothing of it stays behind, and it can try again.
    assert!(!refused.context().runtime.has_session());
    refused.initialize().unwrap();
}

#[test]
fn a_subsystem_may_start_before_control() {
    let scene = Scene::new("early");
    let subsystem = scene.component("qa.rust.early", "publishes: [counter]", |ctx| {
        ctx.register_event_publish_sized::<Int32Value>("counter", 64)
    });
    let control = std::thread::scope(|scope| {
        let start = scope.spawn(|| subsystem.initialize());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!start.is_finished(), "the start did not wait for Control");
        let control = scene.control();
        start.join().unwrap().expect("the start did not reach the Control that came later");
        control
    });
    assert_eq!(subsystem.context().state(), DeviceState::Ready);
    assert_eq!((control.count("register_subsystem"), control.count("request_publish_slots")), (1, 1));
}

#[test]
fn a_target_is_described_only_while_control_knows_it() {
    let scene = Scene::new("target");
    let _control = scene.control();
    let (caller, provider) = (scene.component("qa.rust.caller", "", |_| Ok(())), scene.component("qa.rust.provider", "", |_| Ok(())));
    caller.initialize().unwrap();
    let describe = |target| caller.context().resolve_control_target(target, Duration::from_secs(1));
    assert_eq!(describe(Target::Subsystem("qa.rust.provider")).unwrap(), None);
    provider.initialize().unwrap();
    assert_eq!(describe(Target::Subsystem("qa.rust.provider")).unwrap().unwrap()["control_port"], 41001);
    assert!(matches!(describe(Target::Subsystem(" ")), Err(Error::Contract(_))));
    assert!(describe(Target::Binding("missing")).is_err());
}

#[test]
fn a_permanent_refusal_ends_the_registrations_but_not_the_clock() {
    let scene = Scene::new("permanent");
    let mut control = scene.control();
    control.offers.registration_refusals.lock().unwrap().push_back(reserved_name_refusal());
    let subsystem = scene.component("r2kernel-control-local", "", |_| Ok(()));
    let error = subsystem.initialize().unwrap_err().to_string();
    for part in ["reserved_name", "permanently", "subsystem name is reserved"] {
        assert!(error.contains(part), "{error}");
    }
    assert_eq!(control.count("register_subsystem"), 1);
    subsystem.initialize().unwrap();
    control.offers.registration_refusals.lock().unwrap().push_back(reserved_name_refusal());
    let mark = control.restart_after(Duration::ZERO);
    control.wait_for(mark, "register_subsystem", RECOVERY_BOUND);
    // Past the first retry, which would come after one more period.
    std::thread::sleep(STATUS_PERIOD * 3);
    let after = control.wait_for(mark, "clock_status", RECOVERY_BOUND);
    assert!(after.iter().any(|request| request["cmd"] == "clock_status"));
    let after = control.requests().split_off(mark);
    let count = |command: &str| after.iter().filter(|request| request["cmd"] == command).count();
    assert_eq!((count("register_subsystem"), count("update_subsystem_status")), (1, 1));
    // An operator who fixed the cause can initialize again.
    subsystem.initialize().unwrap();
    assert_eq!(subsystem.context().state(), DeviceState::Ready);
}

#[test]
fn a_running_server_registers_again_with_its_endpoint() {
    run_in_own_group("runtime::tests::server_scenario");
}

#[test]
#[ignore = "run in a child process by a_running_server_registers_again_with_its_endpoint"]
fn server_scenario() {
    let scene = Scene::new("handler");
    let mut control = scene.control();
    let subsystem = scene.component("qa.rust.handler", "procedures: [echo]", |ctx| {
        ctx.bind_control("127.0.0.1", 0)?;
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))
    });
    subsystem.initialize().unwrap();
    assert_eq!(control.count("register_control_handler"), 0, "requests are answered only after the start");
    subsystem.start().unwrap();
    let find = |requests: Vec<JsonValue>| requests.into_iter().find(|request| request["cmd"] == "register_control_handler");
    let first = find(control.requests()).expect("handler registration");
    assert_eq!((&first["bind_host"], &first["port"]), (&json!("127.0.0.1"), &json!(0)));
    let endpoint = std::path::PathBuf::from(first["endpoint"].as_str().unwrap());
    let status = control.statuses().pop().unwrap();
    assert_eq!((&status["lifecycle"], &status["control_port"]), (&json!("Operating"), &json!(41001)));
    let mark = control.restart_after(STATUS_PERIOD + Duration::from_millis(200));
    let again = find(control.wait_for(mark, "register_control_handler", RECOVERY_BOUND))
        .expect("the Control handler was not registered again");
    assert_eq!(again["endpoint"], first["endpoint"], "the server was restarted on a new endpoint");
    assert!(endpoint.exists(), "the endpoint of the running server is gone");
    subsystem.terminate().unwrap();
    assert!(!endpoint.exists());
}

/// Ends a subsystem while its handlers hold contexts: nothing may keep the
/// runtime alive.
#[test]
fn an_ended_subsystem_frees_its_runtime() {
    let scene = Scene::new("freed");
    let _control = scene.control();
    let alive = Arc::new(());
    let held = Arc::clone(&alive);
    let subsystem = scene.component("qa.rust.freed", "procedures: [echo]", move |ctx| {
        let (kept, held) = (ctx.clone(), Arc::clone(&held));
        ctx.register_procedure("echo", move |_, request: Int32Value| {
            let _ = (&kept, &held);
            Ok(request)
        })
    });
    subsystem.initialize().unwrap();
    let runtime = Arc::downgrade(&subsystem.context().runtime);
    assert_eq!(Arc::strong_count(&alive), 3);
    drop(subsystem);
    assert!(runtime.upgrade().is_none(), "a handler kept the runtime alive");
    assert_eq!(Arc::strong_count(&alive), 1);
}

#[test]
fn endpoints_are_registered_only_while_the_subsystem_initializes() {
    let scene = Scene::new("late");
    let _control = scene.control();
    let subsystem = scene.component("qa.rust.late", "procedures: [echo]", |ctx| {
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))?;
        for (result, text) in [
            (ctx.register_procedure("speed", |_, request: Int32Value| Ok(request)),
             "not declared by subsystem manifest or R2Kernel spec contract: qa.rust.late.procedures.speed. Public"),
            (ctx.register_control_endpoint("procedure.call", |_, request: Int32Value| Ok(request)),
             "Control endpoint conflicts with an SDK Protocol topic"),
            (ctx.register_event_publish::<Int32Value>(" "), "publishes endpoint name is required"),
        ] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(text), "{error}");
        }
        Ok(())
    });
    let register = || subsystem.context().register_procedure("late", |_, request: Int32Value| Ok(request));
    assert!(matches!(register(), Err(Error::Contract(_))));
    subsystem.initialize().unwrap();
    assert!(register().unwrap_err().to_string().contains("only in on_initialize"));
    let clash = scene.component("qa.rust.clash", "procedures: [echo], controls: [echo]", |ctx| {
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))?;
        ctx.register_control_endpoint("echo", |_, request: Int32Value| Ok(request))
    });
    let error = clash.initialize().unwrap_err().to_string();
    assert!(error.contains("control endpoint 'echo' conflicts with existing procedure endpoint"), "{error}");
}

/// Failures of the author's code decide the state, and a panic is a failure.
#[test]
fn failing_hooks_leave_the_subsystem_visible_as_error() {
    let scene = Scene::new("hooks");
    let control = scene.control();
    let ended = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&ended);
    let script = Script {
        initialize: Box::new(|ctx| {
            ctx.log().warning("Device", "no answer on port 3");
            Err(Error::refused("device_missing", "the device did not answer"))
        }),
        terminate: Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        ..Script::default()
    };
    let subsystem = scene.subsystem("qa.rust.hooks", "", script);
    let error = subsystem.initialize().unwrap_err();
    assert_eq!(error.code(), Some("device_missing"));
    assert!(error.to_string().contains("last warning or error logged during initialize: [Device] no answer on port 3"), "{error}");
    assert_eq!(control.statuses().last().unwrap()["lifecycle"], "Error");
    assert!(!subsystem.context().request_transition("pause", None));
    drop(subsystem);
    assert_eq!(ended.load(Ordering::SeqCst), 1);

    let panics = scene.subsystem("qa.rust.panics", "", Script { start: Box::new(|_| panic!("no motor")), ..Script::default() });
    panics.initialize().unwrap();
    assert_eq!(panics.start().unwrap_err(), Error::Runtime("panicked: no motor".into()));
    assert_eq!(panics.context().state(), DeviceState::Error);
    // Hooks that the author did not write decline; reset is always there.
    assert!(!panics.context().request_transition("stop", None));
    assert_eq!(panics.context().state(), DeviceState::Error);
    assert!(panics.context().request_transition("reset", None));
    assert_eq!(panics.context().state(), DeviceState::Ready);
    assert!(panics.context().request_transition("fault", Some("test")));
    assert_eq!(panics.context().state(), DeviceState::Faulted);
}

/// Control requests a transition over the notify socket while the hook of
/// that transition talks to Control itself.
#[test]
fn a_requested_transition_runs_away_from_the_announcements() {
    struct Pausing(Sender<bool>);
    impl Subsystem for Pausing {
        type Role = crate::role::App;
        fn on_initialize(&self, _: &Context<crate::role::App>) -> crate::Result<()> { Ok(()) }
        fn on_start(&self, _: &Context<crate::role::App>) -> crate::Result<()> { Ok(()) }
        fn on_terminate(&self, _: &Context<crate::role::App>) -> crate::Result<()> { Ok(()) }
        fn on_reset(&self, _: &Context<crate::role::App>) -> crate::Result<()> { Ok(()) }
        fn on_pause(&self, ctx: &Context<crate::role::App>) -> crate::Result<()> {
            // A hook cannot end its own subsystem.
            let _ = self.0.send(ctx.runtime.terminate().is_err());
            Ok(())
        }
    }
    let scene = Scene::new("transition");
    let control = scene.control();
    let (paused, reports) = channel();
    let subsystem: Running<Pausing> = scene.subsystem("qa.rust.transition", "", Pausing(paused));
    subsystem.initialize().unwrap();
    subsystem.start().unwrap();
    let endpoint = control.requests()[0]["notify_endpoint"].as_str().unwrap().to_string();
    let mut stream = std::os::unix::net::UnixStream::connect(endpoint).unwrap();
    std::io::Write::write_all(&mut stream, json!({"cmd": "lifecycle_transition", "transition": "pause",
        "request_id": "r-1", "reason": "operator request"}).to_string().as_bytes()).unwrap();
    drop(stream);
    assert!(reports.recv_timeout(Duration::from_secs(5)).unwrap(), "a hook ended its own subsystem");
    let deadline = Instant::now() + Duration::from_secs(2);
    while control.statuses().last().unwrap()["lifecycle"] != "Paused" {
        assert!(Instant::now() < deadline, "the state Paused was not reported");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A second start is refused, and the work goes on.
#[test]
fn a_refused_start_keeps_the_state() {
    let scene = Scene::new("start-twice");
    let _control = scene.control();
    let starts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&starts);
    let subsystem = scene.subsystem("qa.rust.start_twice", "", Script {
        start: Box::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
        ..Script::default()
    });
    assert!(matches!(subsystem.start(), Err(Error::Contract(_))));
    assert_eq!(subsystem.context().state(), DeviceState::Booting);
    subsystem.initialize().unwrap();
    subsystem.start().unwrap();
    assert!(matches!(subsystem.start(), Err(Error::Contract(_))));
    assert_eq!((subsystem.context().state(), starts.load(Ordering::SeqCst)), (DeviceState::Operating, 1));
}

/// Two threads that end the same subsystem run its hook once.
#[test]
fn ending_twice_runs_the_hook_once_and_both_wait() {
    let scene = Scene::new("twice");
    let _control = scene.control();
    let (ended, done) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (count, finished) = (Arc::clone(&ended), Arc::clone(&done));
    let subsystem = scene.subsystem("qa.rust.twice", "", Script {
        terminate: Box::new(move |_| {
            std::thread::sleep(Duration::from_millis(100));
            count.fetch_add(1, Ordering::SeqCst);
            finished.store(true, Ordering::SeqCst);
            Ok(())
        }),
        ..Script::default()
    });
    subsystem.initialize().unwrap();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                subsystem.terminate().unwrap();
                assert!(done.load(Ordering::SeqCst), "a caller did not wait for the end");
            });
        }
    });
    assert_eq!(ended.load(Ordering::SeqCst), 1);
}

#[test]
fn settings_are_kept_in_the_user_data_folder() {
    let scene = Scene::new("settings");
    let _control = scene.control();
    let subsystem = scene.component("qa.rust.settings", "", |_| Ok(()));
    let ctx = subsystem.context();
    assert_eq!(ctx.user_data_path(), scene.root.join("qa.rust.settings"));
    assert_eq!(ctx.config("device.port"), None);
    ctx.set_config("device.port", 5);
    ctx.save_config().unwrap();
    ctx.set_config("device.port", "unsaved");
    ctx.reload_config().unwrap();
    assert_eq!(ctx.config("device/port"), Some(json!(5)));
    let again = scene.component("qa.rust.settings", "", |_| Ok(()));
    assert_eq!(again.context().config_data(), *json!({"device": {"port": 5}}).as_object().unwrap());
    // Settings that cannot be read stop the program before it does anything.
    std::fs::write(ctx.user_data_path().join("config"), "device: [").unwrap();
    assert!(matches!(ctx.reload_config(), Err(Error::Config(_))));
}

#[test]
fn frame_transforms_are_reported_at_once_and_repeated_with_the_status() {
    let scene = Scene::new("frames");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.frames", "", |ctx| {
        ctx.set_frame_transform(FrameTransform::new("base", "lidar", [0.1, 0.0, 0.2], [0.0, 0.0, 0.0, 2.0]).fixed())
    });
    subsystem.initialize().unwrap();
    let ctx = subsystem.context();
    let sent = control.wait_for(0, "update_frame_transform", Duration::from_secs(2));
    let update = sent.iter().find(|request| request["cmd"] == "update_frame_transform").unwrap();
    assert_eq!((&update["subsystem"], &update["child_frame"]), (&json!("qa.rust.frames"), &json!("lidar")));
    assert_eq!(update["session_id"], control.requests()[0]["session_id"]);
    assert_eq!(update["transform"]["rotation_xyzw"], json!([0.0, 0.0, 0.0, 1.0]));
    assert_eq!(control.statuses().last().unwrap()["spatial_runtime"], json!({"transforms": [update["transform"]]}));
    assert_eq!(ctx.frame_transforms().len(), 1);
    let mark = control.requests().len();
    assert!(ctx.clear_frame_transform("lidar") && !ctx.clear_frame_transform("lidar"));
    let after = control.wait_for(mark, "update_frame_transform", Duration::from_secs(2));
    assert!(after.iter().any(|request| request["remove"] == true && request["child_frame"] == "lidar"));
    assert!(ctx.lookup_frame_transform("a", " ").unwrap_err().to_string().contains("source_frame and target_frame are required"));
    let error = ctx.lookup_frame_transform("base", "gripper").unwrap_err().to_string();
    assert!(error.contains("Control refused the frame lookup"), "{error}");
}

#[test]
fn messages_known_only_at_run_time_are_converted_as_json() {
    let scene = Scene::new("codec");
    let _control = scene.control();
    let subsystem = scene.component("qa.rust.codec", "", |_| Ok(()));
    assert!(subsystem.context().codec(INT32).is_err(), "nothing is prepared before the initialization");
    subsystem.initialize().unwrap();
    let codec = subsystem.context().codec(INT32).unwrap();
    assert_eq!(codec.fingerprint().unwrap(), Int32Value::FINGERPRINT);
    let bytes = codec.encode_json(&json!({"value": -7})).unwrap();
    assert_eq!(codec.decode_json(&bytes).unwrap(), json!({"value": -7}));
    assert!(codec.encode_json(&json!({"value": "seven"})).is_err());
    assert!(codec.decode_json(b"\xff").is_err());
    let error = subsystem.context().codec("msg.none.v1/None").err().unwrap().to_string();
    assert!(error.contains("msg.none.v1/None is not in the dictionary"), "{error}");
}
