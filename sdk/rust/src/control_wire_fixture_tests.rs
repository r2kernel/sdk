//! The Rust SDK parses the golden Control wire fixtures
//! (`sdk/testdata/wire`), which the Control backend builds with its
//! real code paths and the Python and C++ SDK tests read as well.
use super::*;

fn wire(name: &str) -> JsonValue {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/wire").join(name);
    let fixture: JsonValue = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    serde_json::from_str(fixture["wire"].as_str().unwrap()).unwrap()
}

#[test]
fn route_and_handler_replies() {
    for name in ["resolve-control-target-reply.json", "resolve-control-target-reply-before-status.json"] {
        let reply = wire(name);
        let route = ControlRoute::from_reply(&reply).unwrap();
        assert_eq!((route.host.as_str(), route.port), ("local_control", 0), "{name}");
        let revision = reply["registration_revision"].as_str().expect("registration_revision is a string");
        assert!(revision.len() == 32 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    assert_eq!(ControlRoute::from_reply(&wire("error-reply.json")), None);
    let route = |route: JsonValue| ControlRoute::from_reply(&route).map(|route| (route.host, route.port));
    assert_eq!(route(json!({"host": "10.0.0.2", "control_port": 41001})), Some(("10.0.0.2".into(), 41001)));
    // A target on another host without a port cannot be reached.
    assert_eq!(route(json!({"host": "10.0.0.2", "control_port": 0})), None);
    assert_eq!(route(json!({"host": "", "control_port": 41001})), None);
    assert_eq!(route(json!({"host": "local_control", "control_port": 41001})), None);
    let handler = wire("register-control-handler-reply.json");
    control_reply_refusal(&handler, "Control handler registration").unwrap();
    assert_eq!(ControlHandlerRegistration::from_reply(&handler).control_port as u64, handler["control_port"].as_u64().unwrap());
}

#[test]
fn registration_reply() {
    let reply = wire("register-subsystem-reply.json");
    registration_refusal(&reply).unwrap();
    let info = RegistrationInfo::from_reply(&reply);
    assert_eq!(info.topic_buffer_pool_name, reply["topic_buffer_pool_name"].as_str().unwrap());
    assert_eq!(info.topic_buffer_pool_slot_size as u64, reply["topic_buffer_pool_slot_size"].as_u64().unwrap());
    assert_eq!(info.topic_buffer_pool_slot_count as u64, reply["topic_buffer_pool_slot_count"].as_u64().unwrap());
    assert_eq!(info.local_control_endpoint, reply["control_local_endpoint"].as_str().unwrap());
    assert_eq!(info.clock.source, reply["clock_source"].as_str().unwrap());
    assert_eq!(info.clock.rtt_ns, reply["clock_rtt_ns"].as_i64().unwrap());
    crate::control_shm_memory::Limits::negotiate(&reply).unwrap();
    crate::control_shm_memory::Limits::negotiate(&wire("register-control-handler-reply.json")).unwrap();
}

#[test]
fn acknowledgements_and_refusals() {
    status_acknowledgement(&wire("update-subsystem-status-reply.json")).unwrap();
    assert!(status_acknowledgement(&wire("error-reply.json")).is_err());
    let error = control_reply_refusal(&wire("error-reply.json"), "subscription").unwrap_err();
    assert!(error.to_string().contains("unknown subsystem"), "{error}");
    let retry = registration_refusal(&wire("registration-refusal-reply.json")).unwrap_err();
    let retry = retry.downcast_ref::<RegistrationRetryRefusal>().expect("a retry refusal");
    assert_eq!(retry.reason, "registration_gate_busy");
    assert!(registration_refusal(&wire("error-reply.json")).unwrap_err().downcast_ref::<RegistrationRetryRefusal>().is_none());
}

#[test]
fn explicit_false_overrides_legacy_retry_reasons_only_on_refusal() {
    let mut reply = wire("registration-refusal-reply.json");
    reply["retryable"] = json!(false);
    assert!(registration_refusal(&reply).unwrap_err().is::<PermanentRegistrationRefusal>());
    for flag in [json!(true), json!("false"), JsonValue::Null] {
        reply["retryable"] = flag;
        assert!(registration_refusal(&reply).unwrap_err().is::<RegistrationRetryRefusal>());
    }
    registration_refusal(&json!({"res":"ok","retryable":false})).unwrap();
    let legacy = json!({"res":"error","retryable":false,"reason":"registration_gate_busy"});
    assert!(registration_refusal(&legacy).unwrap_err().is::<RegistrationRetryRefusal>());
}

#[test]
fn lifecycle_transition_requests() {
    use crate::lifecycle::TransitionRequest;
    let with_reason = TransitionRequest::from_message(&wire("lifecycle-transition-notify.json")).unwrap();
    assert_eq!((with_reason.transition.as_str(), with_reason.reason.as_deref()), ("start", Some("operator request")));
    let without = wire("lifecycle-transition-notify-without-reason.json");
    let request = TransitionRequest::from_message(&without).unwrap();
    assert_eq!(request.reason, None);
    assert_eq!(request.request_id, without["request_id"].as_str().unwrap());
    // Only `transition` names the transition, and only a lifecycle message is one.
    let mut legacy = without.clone();
    legacy["action"] = legacy["transition"].take();
    assert_eq!(TransitionRequest::from_message(&legacy).unwrap().transition, "");
    assert!(TransitionRequest::from_message(&wire("notify-subscriber.json")).is_none());
}

#[test]
fn publisher_offers_follow_replay_existing() {
    use crate::event_stream::PublisherOffer;
    for (name, replay) in [("notify-publisher.json", true), ("notify-publisher-late-subscriber.json", false)] {
        let message = wire(name);
        let offer = PublisherOffer::from_notification(&message).unwrap();
        assert_eq!(offer.replay_existing, replay, "{name}");
        assert_eq!((offer.topic.as_str(), offer.publisher.as_str()), ("scan", "component.wire_publisher"));
        assert_eq!(offer.queue_depth as u64, message["queue_depth"].as_u64().unwrap());
        assert_eq!(offer.lock_name.as_deref(), message["lock_name"].as_str());
    }
    let reply = wire("request-publish-slots-reply.json");
    control_reply_refusal(&reply, "publish slot request").unwrap();
    assert!(reply["subscribers"].as_array().unwrap().iter().all(|row| row["subscriber"].is_string() && row["lock_name"].is_string()));
    let subscription = wire("register-subscription-reply.json");
    control_reply_refusal(&subscription, "subscription").unwrap();
    assert!(subscription["publishers"][0]["publish_slot_index"].is_u64());
}
