//! Who a Gateway accepts as the source of a Control request.
use serde_json::json;

use super::*;
use crate::control_runtime::{ControlRequest, ControlResponse};
use crate::fake_control::{provides, FakeControl, Scene};
use crate::msg::core::common::primitive::v1::Int32Value;
use crate::serving::Plane;
use crate::{Running, Subsystem};

struct Device;

impl Subsystem for Device {
    type Role = Gateway;
    fn on_initialize(&self, ctx: &Context<Gateway>) -> Result<()> {
        ctx.register_control_endpoint("cycle", |call, request: Int32Value| {
            call.context().validate_control_authority("test", call).map(|_| request)
        })
    }
    fn on_start(&self, _: &Context<Gateway>) -> Result<()> {
        Ok(())
    }
    fn on_terminate(&self, _: &Context<Gateway>) -> Result<()> {
        Ok(())
    }
    fn on_reset(&self, _: &Context<Gateway>) -> Result<()> {
        Ok(())
    }
}

const TARGET: &str = "gateway.motor.test";

fn device(scene: &Scene) -> (Running<Device>, FakeControl) {
    (scene.subsystem("gateway.motor", &provides("controls: [cycle]"), Device), scene.control())
}

/// A binding of `source` to the interface `test` with `changes`.
fn row(source: &str, changes: JsonValue) -> JsonValue {
    let (subsystem, requirement) = source.rsplit_once('.').unwrap();
    let mut row = json!({
        "target": TARGET, "target_subsystem": "gateway.motor", "provider_interface": "test", "state": "bound",
        "source": source, "source_subsystem": subsystem, "requirement": requirement,
    });
    for (key, value) in changes.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn set(control: &FakeControl, rows: JsonValue) {
    let status = json!({"ok": true, "res": "ok", "bindings": rows});
    control.offers.replies.lock().unwrap().insert("binding_status", status);
}

#[test]
fn bound_subsystems_are_found_by_their_requirement() {
    let scene = Scene::new("sessions");
    let (gateway, control) = device(&scene);
    let ctx = gateway.context();
    set(&control, json!([
        row("component.arm.motor", json!({})),
        row("component.log.lamp", json!({"target": "gateway.lamp.light", "target_subsystem": "gateway.lamp", "provider_interface": "light"})),
        {"target": "", "state": "unbound", "explicit_unbound": true},
    ]));
    assert_eq!(ctx.bound_control_session("test", "component.arm").unwrap(), "component.arm.motor");
    assert_eq!(ctx.bound_control_owner(" test ").unwrap(), "component.arm");
    let refused = ctx.bound_control_session("test", "component.leg").unwrap_err();
    assert_eq!(refused, Error::refused("",
        "No runtime binding from source subsystem component.leg targets gateway Control interface gateway.motor.test"));
    set(&control, json!([row("component.arm.motor", json!({})), row("component.arm.spare", json!({}))]));
    assert_eq!(ctx.bound_control_sessions("test").unwrap().len(), 2);
    assert!(ctx.bound_control_session("test", "component.arm").unwrap_err().to_string().contains("found 2 source references"));
    assert!(ctx.bound_control_owner("test").unwrap_err().to_string().contains("found 2 source references"));
    set(&control, json!([]));
    assert!(ctx.bound_control_owner("test").unwrap_err().to_string().contains("No active runtime binding"));
    assert!(ctx.bound_control_session("test", " ").unwrap_err().to_string().contains("must be a non-empty string"));
    assert!(ctx.bound_control_sessions("other").unwrap_err().to_string().contains("is not declared: gateway.motor.other"));
}

/// A gateway must not guess who may move its device.
#[test]
fn a_contradictory_binding_table_gives_no_owner() {
    let scene = Scene::new("contradictory");
    let (gateway, control) = device(&scene);
    let source = "component.arm.motor";
    for (rows, text) in [
        (json!([7]), "malformed binding at index 0"),
        (json!([{"state": "bound"}]), "without a valid target at index 0"),
        (json!([{"target": "", "state": "unbound"}]), "without a valid target at index 0"),
        (json!([row(source, json!({"target": "gateway.motor.old"}))]), "inconsistent target metadata"),
        (json!([row(source, json!({"target_subsystem": "gateway.lamp"}))]), "inconsistent target subsystem"),
        (json!([row(source, json!({"provider_interface": "old"}))]), "inconsistent provider interface"),
        (json!([row(source, json!({"state": "source_missing"}))]), "is not bound (state=\"source_missing\")"),
        (json!([row(source, json!({"source_subsystem": null}))]), "no valid source subsystem"),
        (json!([row(source, json!({"source": ""}))]), "no valid source reference"),
        (json!([row(source, json!({"source": "motor"}))]), "an invalid source reference"),
        (json!([row(source, json!({"source_subsystem": "component.leg"}))]), "inconsistent source metadata"),
        (json!([row(source, json!({"requirement": "wing"}))]), "inconsistent source requirement"),
        (json!([row(source, json!({})), row(source, json!({}))]), "duplicate source reference component.arm.motor"),
        (json!({}), "no structured bindings list"),
    ] {
        set(&control, rows.clone());
        let error = gateway.context().bound_control_sessions("test").unwrap_err().to_string();
        assert!(error.contains(text), "{rows}: {error}");
    }
    control.offers.replies.lock().unwrap().insert("binding_status", json!({"status": "error", "error": "busy"}));
    assert!(gateway.context().bound_control_sessions("test").unwrap_err().to_string().contains("unsuccessful or malformed"));
}

/// When Control proves callers, a request must belong to the registration and
/// the binding that are valid now.
#[test]
fn only_the_present_owner_may_use_the_device() {
    let scene = Scene::new("authority");
    let (gateway, control) = device(&scene);
    gateway.initialize().unwrap();
    let runtime = &gateway.context().runtime;
    runtime.servers.admission.set_open(Plane::Control, true);
    let payload = runtime.registry().unwrap().encode(&Int32Value { value: 1 }).unwrap();
    let request = |sender: String| -> ControlResponse {
        runtime.dispatch(ControlRequest {
            sender, manager_verified: true, topic: "cycle".into(), payload: payload.clone(), timestamp_ns: 0,
            period_ms: 10.0, deadline_ms: 100.0,
        })
    };
    let refused = |sender: String, text: &str| {
        let response = request(sender);
        let answer = String::from_utf8(response.payload).unwrap();
        assert!(response.status == 1 && answer.contains(text), "{} {answer}", response.status);
    };
    let owner = "component.arm.motor";
    // Without a proven identity only the name is compared.
    set(&control, json!([row(owner, json!({}))]));
    assert_eq!(request("component.arm".into()).status, 0);
    refused("component.leg".into(), "test source is bound to component.arm; received Control request from component.leg");

    let proven = |changes: JsonValue| {
        let mut identity = json!({
            "peer": "local", "epoch": "1", "source": "component.arm", "source_session": "s1", "source_registration": "11",
            "source_reference": owner, "target": "gateway.motor", "target_session": "t1", "target_registration": "21",
            "interface": "test", "binding_revision": "31", "topic": "cycle",
        });
        for (key, value) in changes.as_object().unwrap() {
            identity[key] = value.clone();
        }
        format!("__r2kernel_authority_v1__:{identity}")
    };
    let epoch = json!({
        "source_peer_id": "local", "source_session_id": "s1", "target_session_id": "t1", "source_registration_revision": "11",
        "target_registration_revision": "21", "binding_revision": "31",
    });
    set(&control, json!([row(owner, epoch.clone())]));
    assert_eq!(request(proven(json!({}))).status, 0);
    let authority = gateway.context().bound_control_authority("test").unwrap();
    assert_eq!((authority.source.as_str(), authority.binding_revision.as_deref()), ("component.arm", Some("31")));
    let stale = "registration or binding epoch does not match the bound owner";
    refused("component.arm".into(), stale);
    for field in ["peer", "source_session", "target_session", "source_registration", "target_registration", "binding_revision"] {
        refused(proven(json!({field: "before"})), stale);
    }
    set(&control, json!([row(owner, epoch.clone()), row("component.leg.motor", epoch)]));
    refused(proven(json!({})), "missing or ambiguous");
    set(&control, json!([row(owner, json!({"source_subsystem": "component.leg"}))]));
    refused(proven(json!({})), "inconsistent source metadata");
}
