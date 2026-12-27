//! The manifest, the deployment and the launch bindings of a subsystem.
use serde_json::json;

use super::*;
use crate::fake_control::{provides, Scene, Script};
use crate::msg::core::common::primitive::v1::Int32Value;
use crate::{DeviceState, Running};

const NEEDS: &str = "requires: {motor: {visibility: internal, contract: private.motor.v1}, \
                     lamp: {visibility: internal, contract: private.lamp.v1, required: false}}";

fn log_of(scene: &Scene, name: &str) -> String {
    let folder = scene.root.join(name).join("log");
    std::fs::read_dir(folder).unwrap().map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap()).collect()
}

fn refusal(scene: &Scene, options: Options) -> String {
    scene.start(options, Script::default()).err().expect("the subsystem was created").to_string()
}

#[test]
fn the_manifest_must_fit_the_program() {
    let scene = Scene::new("fits");
    let missing = Options { manifest_path: None, user_data_path: Some(scene.root.join("a/b/userdata")), ..Options::new("qa.rust.none") };
    assert!(refusal(&scene, missing).starts_with("Subsystem manifest is required for qa.rust.none. Pass manifest_path"));
    let mut other = scene.options::<Script>("qa.rust.one", "");
    other.name = "qa.rust.two".into();
    assert!(refusal(&scene, other).contains("Subsystem name 'qa.rust.two' does not match manifest subsystem.name 'qa.rust.one'"));
    let options = scene.options::<Script>("qa.rust.role", "");
    let path = options.manifest_path.clone().unwrap();
    std::fs::write(&path, std::fs::read_to_string(&path).unwrap().replace("component", "app")).unwrap();
    assert_eq!(refusal(&scene, options), format!(
        "Subsystem qa.rust.role requires subsystem.role 'component', but manifest {} declares 'app'",
        path.canonicalize().unwrap().display()));
}

#[test]
fn every_declared_endpoint_must_be_registered() {
    let scene = Scene::new("registered");
    let control = scene.control();
    let subsystem = scene.component("qa.rust.part", "procedures: [echo, stop], publishes: [state]", |ctx| {
        ctx.register_procedure("echo", |_, request: Int32Value| Ok(request))
    });
    assert_eq!(subsystem.initialize().unwrap_err().to_string(),
        "Manifest endpoint is not registered at runtime: test.procedures.stop; \
         Manifest endpoint is not registered at runtime: test.publishes.state");
    assert_eq!(control.statuses().last().unwrap()["lifecycle"], "Error");
}

/// The status carries the manifest, and a missing required binding is shown to
/// the operator although the subsystem itself is ready.
#[test]
fn a_subsystem_without_a_required_binding_is_shown_as_waiting() {
    let scene = Scene::new("waiting");
    let control = scene.control();
    let subsystem = scene.subsystem("qa.rust.waits", NEEDS, Script::default());
    assert_eq!(subsystem.context().state(), DeviceState::WaitingBinding);
    subsystem.initialize().unwrap();
    let status = control.statuses().pop().unwrap();
    assert_eq!((&status["lifecycle"], &status["reported_lifecycle"]), (&json!("WaitingBinding"), &json!("Ready")));
    assert_eq!(status["binding_errors"], json!(["Required binding is missing: qa.rust.waits.motor"]));
    assert_eq!((&status["manifest"]["name"], &status["manifest"]["role"]), (&json!("qa.rust.waits"), &json!("component")));
    assert_eq!(status["interfaces"]["requires"]["motor"]["contract"], "private.motor.v1");
    assert_eq!(status["spatial_runtime"], json!({"transforms": []}));
    let log = log_of(&scene, "qa.rust.waits");
    assert!(log.contains("Subsystem qa.rust.waits is waiting for runtime binding(s): motor"), "{log}");
    subsystem.start().unwrap();
    assert_eq!(control.statuses().last().unwrap()["lifecycle"], "WaitingBinding");

    let mut options = scene.options::<Script>("qa.rust.bound", NEEDS);
    options.launch_bindings.insert("motor".into(), "gateway.motor.drive".into());
    let bound = scene.start(options, Script::default()).unwrap();
    assert_eq!(bound.context().state(), DeviceState::Booting);
    bound.initialize().unwrap();
    let status = control.statuses().pop().unwrap();
    assert_eq!(status["lifecycle"], "Ready");
    assert_eq!(status["bindings"][0]["target"], "gateway.motor.drive");
    assert!(log_of(&scene, "qa.rust.bound").contains("Launch binding validation passed [motor->gateway.motor.drive]"));
}

#[test]
fn a_deployment_connects_the_requirements() {
    let scene = Scene::new("deployed");
    let control = scene.control();
    let motor = provides("procedures: [spin]").replace("test:", "drive:").replace("private.test.v1", "private.motor.v1");
    let options = scene.options::<Script>("component.motor", &motor);
    let mut consumer = scene.options::<Script>("component.wheel", NEEDS);
    let deployment = scene.root.join("robot.deployment.yaml");
    std::fs::write(&deployment, "kind: r2kernel.deployment\nversion: 1\nsubsystems:\n\
        \x20 component.motor: {manifest: ./component.motor.yaml}\n\x20 component.wheel: {manifest: ./component.wheel.yaml}\n\
        bindings:\n\x20 component.wheel.motor: {to: component.motor.drive}\n").unwrap();
    consumer.deployment_manifest_path = Some(deployment);
    assert!(options.manifest_path.unwrap().exists());
    let subsystem: Running<Script> = scene.start(consumer, Script::default()).unwrap();
    assert_eq!(subsystem.context().state(), DeviceState::Booting);
    let bound = subsystem.context().resolve_binding("motor").unwrap();
    assert_eq!((bound.target_subsystem.as_str(), bound.provider_interface.as_str()), ("component.motor", "drive"));
    subsystem.initialize().unwrap();
    assert_eq!(control.statuses().last().unwrap()["bindings"][0]["target"], "component.motor.drive");
    assert!(log_of(&scene, "component.wheel").contains("Binding validation passed [motor->component.motor.drive]"));
}

#[test]
fn launch_bindings_of_the_launcher_replace_those_of_the_program() {
    let scene = Scene::new("launch");
    let options = scene.options::<Script>("qa.rust.launch", NEEDS);
    let manifest = crate::manifest::load_subsystem_manifest(options.manifest_path.unwrap(), None).unwrap();
    let program = BTreeMap::from([("motor".to_string(), "a.b".to_string()), ("lamp".into(), "gateway.lamp.light".into())]);
    let bindings = read_launch_bindings(&manifest, &program, r#"{"motor": "gateway.motor.drive"}"#).unwrap();
    assert_eq!(bindings["motor"], BindingReference::new("gateway.motor", "drive"));
    assert_eq!(bindings["lamp"].format(), "gateway.lamp.light");
    for (environment, text) in [
        ("[", "R2KERNEL_BINDINGS must be a JSON object: "),
        ("[]", "R2KERNEL_BINDINGS must be a JSON object"),
        (r#"{" ": "a.b"}"#, "R2KERNEL_BINDINGS contains an empty requirement name"),
        (r#"{"wing": "a.b"}"#, "R2KERNEL_BINDINGS references unknown required interface for qa.rust.launch: wing"),
        (r#"{"motor": "drive"}"#, "R2KERNEL_BINDINGS.motor must use '<subsystem>.<interface>': 'drive'"),
        (r#"{"motor": null}"#, "R2KERNEL_BINDINGS.motor must use '<subsystem>.<interface>': ''"),
    ] {
        let error = read_launch_bindings(&manifest, &BTreeMap::new(), environment).unwrap_err().to_string();
        assert!(error.starts_with(text), "{environment}: {error}");
    }
    assert!(read_launch_bindings(&manifest, &BTreeMap::new(), "  ").unwrap().is_empty());
}

/// Raw bytes on a Control topic hide its messages, so only private wiring may
/// use them.
#[test]
fn raw_control_needs_a_private_declaration_without_message_types() {
    let scene = Scene::new("rawrule");
    let _control = scene.control();
    let initialize = |name: &str, interfaces: &str, topic: &'static str| {
        scene.subsystem(name, interfaces, Script {
            initialize: Box::new(move |ctx| ctx.register_raw_control_endpoint(topic, |_, payload| Ok((0, payload.to_vec())))),
            ..Script::default()
        }).initialize().map_err(|error| error.to_string())
    };
    let private = provides("controls: [exchange]");
    initialize("qa.rust.raw", &private, "exchange").unwrap();
    let labels = |request: &str| private.replace("endpoints:", &format!("labels: {{request_type: {request}, response_type: bytes}}, endpoints:"));
    initialize("qa.rust.bytes", &labels("bytes"), "exchange").unwrap();
    assert_eq!(initialize("qa.rust.typed", &labels("int32"), "exchange").unwrap_err(),
        "Raw Control 'exchange' contradicts declared request/response type labels");
    assert_eq!(initialize("qa.rust.public", "provides: {imu: {contract: api.sensor.imu.source.v1}}", "imu_cycle").unwrap_err(),
        "Raw Control 'imu_cycle' cannot replace a typed contract endpoint");
}

#[test]
fn a_sample_in_another_frame_is_not_published() {
    use crate::msg::core::common::primitive::v1::StringValue;
    let scene = Scene::new("frameport");
    let mut package = Package::load(&scene.options::<Script>("qa.rust.frame", ""), &scene.root, "component",
        &Logger::new("qa.rust.frame", crate::LogLevel::Error, &scene.root)).unwrap();
    let port = ProvidedFramePort {
        field: "value".into(), port: "mount".into(), frame: "base_link".into(), contract: "api.sensor.v1".into(),
    };
    package.frames.insert("samples".into(), vec![port, ProvidedFramePort {
        field: "unknown".into(), port: "other".into(), frame: "map".into(), contract: "api.sensor.v1".into(),
    }]);
    let sample = |frame: &str| StringValue { value: frame.into() };
    package.check_frames("samples", &sample("base_link")).unwrap();
    package.check_frames("other", &sample("lidar")).unwrap();
    assert_eq!(package.check_frames("samples", &sample("lidar")).unwrap_err().to_string(),
        "frame_mismatch: samples.value is 'lidar', but spatial port 'mount' has frame 'base_link' (api.sensor.v1); \
         the sample was not published");
    assert!(package.check_frames("samples", &Int32Value { value: 1 }).is_ok(), "the codec reports a field without text");
}
