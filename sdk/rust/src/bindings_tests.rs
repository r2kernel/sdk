//! Resolving, listing and changing bindings against a fake Control.
use super::*;
use crate::fake_control::{FakeControl, Scene, Script};
use crate::{Running, Target};

const SECOND: Duration = Duration::from_secs(1);
const SOURCE: &str = "qa.rust.caller.motor";

struct Caller {
    subsystem: Running<Script>,
    control: FakeControl,
    _scene: Scene,
}

impl Caller {
    fn new(tag: &str, launch: Option<&str>) -> Self {
        let scene = Scene::new(tag);
        let control = scene.control();
        let mut options = scene.options::<Script>("qa.rust.caller",
            "requires: {motor: {visibility: internal, contract: private.motor.v1}}");
        options.launch_bindings.extend(launch.map(|target| ("motor".to_string(), target.to_string())));
        Self { subsystem: scene.start(options, Script::default()).unwrap(), control, _scene: scene }
    }

    fn context(&self) -> &Context<crate::role::Component> {
        self.subsystem.context()
    }

    fn reply(&self, command: &'static str, reply: JsonValue) {
        self.control.offers.replies.lock().unwrap().insert(command, reply);
    }

    /// What a call to the binding finds.
    fn call(&self) -> Result<String> {
        self.context().runtime.resolve(Target::Binding("motor"), Instant::now() + SECOND)
    }
}

/// The row of a working binding with `changes`.
fn row(changes: JsonValue) -> JsonValue {
    let contract = "private.motor.v1";
    let mut row = json!({
        "runtime": true, "source_subsystem": "qa.rust.caller", "requirement": "motor", "source": SOURCE, "state": "bound",
        "target": "gateway.motor.drive", "required_contract": contract, "contract": contract, "provided_contract": contract,
        "resolved_target_subsystem": "gateway.motor", "resolved_provider_interface": "drive",
    });
    for (key, value) in changes.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn bound(changes: JsonValue) -> JsonValue {
    json!({"ok": true, "res": "ok", "binding": row(changes)})
}

fn missing(reason: &str, binding: JsonValue) -> JsonValue {
    json!({"ok": false, "res": "missing", "reason": reason, "subsystem": "qa.rust.caller", "requirement": "motor",
           "source": SOURCE, "binding": binding})
}

#[test]
fn a_call_uses_only_the_binding_that_control_has() {
    let caller = Caller::new("bound", Some("gateway.old.drive"));
    caller.reply("binding_resolve", bound(json!({})));
    assert_eq!(caller.call().unwrap(), "gateway.motor");
    let request = caller.control.requests().pop().unwrap();
    assert_eq!(request, json!({"cmd": "binding_resolve", "subsystem": "qa.rust.caller", "requirement": "motor"}));
    // Not connected yet, or the subsystem has just registered again.
    for reply in [
        missing("not_bound", JsonValue::Null),
        missing("source_registration_pending", row(json!({"state": "registration_changed"}))),
    ] {
        caller.reply("binding_resolve", reply);
        assert_eq!(caller.context().resolve_runtime_binding("motor", SECOND).unwrap(), None);
        assert_eq!(caller.call().unwrap_err(), Error::NotBound(format!("Runtime binding is not ready: {SOURCE}")));
    }
    let undeclared = caller.context().resolve_runtime_binding("wing", SECOND).unwrap_err();
    assert_eq!(undeclared, Error::Contract("Subsystem qa.rust.caller does not declare required interface: wing".into()));
    assert!(matches!(caller.context().resolve_runtime_binding("motor", Duration::ZERO), Err(Error::Timeout(_))));
}

#[test]
fn an_answer_about_another_binding_is_refused() {
    let caller = Caller::new("strict", Some("gateway.old.drive"));
    let unbound = |subsystem: &str| json!({"ok": false, "res": "unbound", "runtime": true, "subsystem": subsystem,
        "requirement": "motor", "source": SOURCE});
    for (reply, text) in [
        (unbound("qa.rust.caller"), "Runtime binding is explicitly unbound: qa.rust.caller.motor"),
        (unbound("qa.rust.other"), "Runtime binding subsystem mismatch"),
        (missing("not_bound", json!({})), "malformed not_bound response"),
        (missing("source_registration_pending", JsonValue::Null), "malformed pending binding"),
        (missing("source_registration_pending", row(json!({}))), "unexpected state for qa.rust.caller.motor: bound"),
        (missing("contract_mismatch", JsonValue::Null), "resolve failed for qa.rust.caller.motor: contract_mismatch"),
        (json!({"ok": true, "res": "ok"}), "malformed binding"),
        (bound(json!({"runtime": false})), "not marked runtime"),
        (bound(json!({"source_subsystem": "qa.rust.other"})), "Runtime binding subsystem mismatch"),
        (bound(json!({"requirement": "wing"})), "Runtime binding requirement mismatch"),
        (bound(json!({"source": "qa.rust.caller.wing"})), "Runtime binding source mismatch"),
        (bound(json!({"contract": "private.lamp.v1"})), "expected private.motor.v1, got \"private.lamp.v1\""),
        (bound(json!({"provided_contract": null})), "Runtime binding provider contract mismatch"),
        (bound(json!({"state": "target_missing"})), "is not callable: qa.rust.caller.motor state=target_missing"),
        (bound(json!({"resolved_target_subsystem": " "})), "has no resolved provider target"),
        (json!({"status": "error", "error": "busy"}), "invalid response for qa.rust.caller.motor: busy"),
        (json!([]), "invalid response for qa.rust.caller.motor: unknown response"),
    ] {
        caller.reply("binding_resolve", reply.clone());
        let error = caller.call().unwrap_err().to_string();
        assert!(error.contains(text), "{reply}: {error}");
    }
}

/// Questions about the binding also know how the robot was started.
#[test]
fn a_question_falls_back_to_the_launcher() {
    let caller = Caller::new("fallback", Some("gateway.old.drive"));
    let context = caller.context();
    assert_eq!(context.binding_target("motor").unwrap(), "gateway.old");
    caller.reply("binding_status", json!({"ok": true, "res": "ok", "bindings": [
        row(json!({})), row(json!({"source_subsystem": "qa.rust.other"})), row(json!({"requirement": "wing"})), 7,
    ]}));
    assert_eq!(context.launch_bindings()["motor"].format(), "gateway.old.drive");
    assert_eq!(context.runtime_bindings().len(), 1);
    assert_eq!(context.effective_bindings()["motor"].format(), "gateway.motor.drive");
    caller.reply("binding_status", json!({"ok": true, "res": "ok", "bindings": [row(json!({"target": "drive"}))]}));
    assert_eq!(context.effective_bindings()["motor"].format(), "gateway.old.drive");
    caller.reply("binding_resolve", bound(json!({})));
    assert_eq!(context.binding_target("motor").unwrap(), "gateway.motor");
    caller.reply("binding_resolve", json!({"ok": false, "res": "unbound", "runtime": true}));
    assert!(matches!(context.resolve_binding("motor"), Err(Error::NotBound(_))));

    let mut unconnected = Caller::new("nolaunch", None);
    assert_eq!(unconnected.context().resolve_binding("motor").unwrap_err(),
        Error::NotBound(format!("Required binding is missing: {SOURCE}")));
    unconnected.control.stop();
    assert!(unconnected.context().runtime_bindings().is_empty());
    assert!(matches!(unconnected.context().resolve_binding("motor"), Err(Error::NotBound(_))));
    assert!(matches!(unconnected.call(), Err(Error::Runtime(_))));
}

#[test]
fn a_subsystem_connects_its_own_requirement() {
    let caller = Caller::new("self", None);
    let context = caller.context();
    caller.reply("binding_self_set", json!({"ok": true, "res": "ok", "binding": {"origin": "self"}}));
    assert_eq!(context.bind_requirement("motor", "gateway.motor.drive", SECOND).unwrap(), json!({"origin": "self"}));
    let request = caller.control.requests().pop().unwrap();
    assert_eq!((&request["requirement"], &request["target"]), (&json!("motor"), &json!("gateway.motor.drive")));
    assert_eq!(request["session_id"], context.runtime.orch.session_id());
    caller.reply("binding_self_unset", json!({"ok": true, "res": "ok", "removed": false}));
    assert!(!context.unbind_requirement("motor", SECOND).unwrap());
    caller.reply("binding_self_set", json!({"ok": false, "reason": "self_binding_disabled", "error": "not allowed here"}));
    let refused = context.bind_requirement("motor", "gateway.motor.drive", SECOND).unwrap_err();
    assert_eq!(refused, Error::refused("self_binding_disabled", "not allowed here"));
    assert_eq!(context.bind_requirement("motor", " ", SECOND).unwrap_err(),
        Error::Contract("binding_self_set: target must be a non-empty string".into()));
    assert_eq!(context.unbind_requirement("motor", Duration::ZERO).unwrap_err(),
        Error::Timeout("binding_self_unset deadline exceeded".into()));
}
