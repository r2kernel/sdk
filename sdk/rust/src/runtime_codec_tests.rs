//! Preparation of the messages that a subsystem and its contracts use.
use super::*;
use crate::prepared_codec::{CodecWorkspace, NodeKind};
use serde_json::json;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

fn custom_root() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "r2kernel-rust-prepared-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    for directory in [
        "messages/msg/fixture/codec",
        "apis/api/fixture/codec",
        "components/component/fixture/codec",
    ] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(root.join("messages/msg/fixture/codec/v1.yaml"),"version: 1\nid: msg.fixture.codec.v1\nkind: message_set\nmessages:\n  In:\n    fields:\n      - {name: value, type: int32}\n  Out:\n    fields:\n      - {name: value, type: int32}\n").unwrap();
    fs::write(root.join("apis/api/fixture/codec/v1.yaml"),"id: api.fixture.codec.v1\nimports: {msg.fixture.codec: v1}\nevents:\n  - {topic: data, type: msg.fixture.codec/In}\ncontrols:\n  - {topic: command, request: msg.fixture.codec/In, response: msg.fixture.codec/Out}\nprocedures:\n  - {name: echo, request: msg.fixture.codec/In, response: msg.fixture.codec/Out}\noperations:\n  - {name: run, request: msg.fixture.codec/In, feedback: msg.fixture.codec/Out, result: msg.fixture.codec/Out, state: string}\n").unwrap();
    fs::write(root.join("components/component/fixture/codec/v1.yaml"),"id: component.fixture.codec.v1\nconformance_apis: [api.fixture.codec.v1]\nspatial: {participation: none, ports: {}}\n").unwrap();
    root
}
fn declared_fixture() -> DeclaredSubsystem {
    let mut declared = DeclaredSubsystem::default();
    declared.declare_component("component.fixture.codec.v1");
    declared
        .register_event_publish("data", "msg.fixture.codec.v1/In")
        .register_control(
            "command",
            "msg.fixture.codec.v1/In",
            "msg.fixture.codec.v1/Out",
            None,
        )
        .register_procedure(
            "echo",
            "msg.fixture.codec.v1/In",
            "msg.fixture.codec.v1/Out",
            None,
        )
        .register_operation(
            "run",
            "msg.fixture.codec.v1/In",
            "msg.fixture.codec.v1/Out",
            "msg.fixture.codec.v1/Out",
            "string",
            None,
        );
    declared
}
#[test]
fn initialization_registry_covers_registered_and_declared_contract_graphs() {
    let root = custom_root();
    let (registry, report) = prepare_registry(
        &mut declared_fixture(),
        &BTreeSet::new(), &[],
        Some(vec![root.clone()]),
    )
    .unwrap();
    assert!(report.ok());
    for reference in ["msg.fixture.codec.v1/In", "msg.fixture.codec.v1/Out"] {
        let metadata = registry.get(reference).unwrap().metadata();
        assert_eq!(metadata.source, "dynamic");
        assert_eq!(metadata.fingerprint.len(), 64);
        assert_eq!(
            registry.contract_codecs["component.fixture.codec.v1"][reference],
            *metadata
        );
        assert_eq!(
            registry.contract_codecs["api.fixture.codec.v1"][reference],
            *metadata
        );
    }
    let status = serde_json::to_value(registry.metadata()).unwrap();
    assert_eq!(
        status["msg.fixture.codec.v1/In"]["ref"],
        "msg.fixture.codec.v1/In"
    );
    assert_eq!(registry.metadata().len(), 5);
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn snapshot_contract_loader_and_prepared_packets_survive_source_edits() {
    let root = custom_root();
    let context = PreparedSchemaContext::new(Some(vec![root.clone()])).unwrap();
    let codec = context.prepare("msg.fixture.codec.v1/In").unwrap();
    let old =
        crate::contract::load_api_contract_spec("api.fixture.codec.v1", &context)
            .unwrap();
    let path = root.join("apis/api/fixture/codec/v1.yaml");
    let text = fs::read_to_string(&path).unwrap().replace(
        "request: msg.fixture.codec/In",
        "request: msg.fixture.codec/Out",
    );
    fs::write(path, text).unwrap();
    let path = root.join("messages/msg/fixture/codec/v1.yaml");
    let text = fs::read_to_string(&path).unwrap().replace("int32", "int64");
    fs::write(path, text).unwrap();
    assert_eq!(
        crate::contract::load_api_contract_spec("api.fixture.codec.v1", &context)
            .unwrap(),
        old
    );
    let fresh = PreparedSchemaContext::new(Some(vec![root.clone()])).unwrap();
    assert_ne!(
        fresh
            .prepare("msg.fixture.codec.v1/In")
            .unwrap()
            .metadata()
            .fingerprint,
        codec.metadata().fingerprint
    );
    let new = crate::contract::load_api_contract_spec("api.fixture.codec.v1", &fresh)
        .unwrap();
    assert_eq!(new.procedures[0].request, "msg.fixture.codec.v1/Out");
    drop(context);
    let mut workspace = CodecWorkspace::new();
    assert_eq!(
        codec
            .encode_json(&json!({"value":9}), &mut workspace)
            .unwrap()
            .len(),
        8
    );
    fs::remove_dir_all(root).unwrap();
}
#[test]
fn native_wrapper_preserves_canonical_bytes_and_borrowed_nodes() {
    let context = PreparedSchemaContext::new(Some(vec![])).unwrap();
    let codec = context
        .prepare("msg.core.common.primitive.v1/Int32Value")
        .unwrap();
    let mut root = NodeKind::Message.node();
    root.children_start = 1;
    root.children_count = 1;
    let mut scalar = NodeKind::Int32.node();
    scalar.bits = (-7i32) as u64;
    let mut workspace = CodecWorkspace::new();
    // SAFETY: the nodes hold no pointers, and the root names the one child.
    let wire = unsafe { codec.encode_nodes(&[root, scalar], &mut workspace).unwrap() }.to_vec();
    assert_eq!(
        wire,
        crate::library::encode_message_json(
            "msg.core.common.primitive.v1/Int32Value",
            br#"{"value":-7}"#
        )
        .unwrap()
    );
    let nodes = codec.decode_nodes(&wire, &mut workspace).unwrap();
    assert_eq!(nodes[1].bits, u32::MAX as u64 - 6);
    assert_eq!(nodes[0].children_count, 1);
    assert_eq!(
        codec.decode_json(&wire, &mut workspace).unwrap(),
        json!({"value":-7})
    );
}
#[test]
fn an_unknown_message_and_a_malformed_dictionary_are_refused() {
    let mut declared = DeclaredSubsystem::default();
    declared.register_event_publish("data", "msg.not_installed.v1/Missing");
    let error = prepare_registry(&mut declared, &BTreeSet::new(), &[], Some(vec![])).err().unwrap();
    assert!(error.to_string().contains("not found"), "{error}");
    let root = custom_root();
    fs::write(root.join("messages/msg/fixture/codec/v1.yaml"), "malformed: [").unwrap();
    assert!(prepare_registry(&mut declared_fixture(), &BTreeSet::new(), &[], Some(vec![root.clone()])).is_err());
    fs::remove_dir_all(root).unwrap();
}

/// An endpoint whose code says nothing about timing takes the rule of its
/// contract; an explicit other rule is a mismatch.
#[test]
fn undeclared_timing_comes_from_the_contract() {
    let root = custom_root();
    let path = root.join("apis/api/fixture/codec/v1.yaml");
    let text = fs::read_to_string(&path).unwrap()
        .replace("{topic: command,", "{topic: command, timing_support: required,");
    fs::write(path, text).unwrap();
    let mut declared = declared_fixture();
    prepare_registry(&mut declared, &BTreeSet::new(), &[], Some(vec![root.clone()])).unwrap();
    assert_eq!(declared.control_contracts()["command"].timing_support, "required");
    assert_eq!(declared.procedure_contracts()["echo"].timing_support, "none");
    let mut declared = declared_fixture();
    declared.register_control("command", "msg.fixture.codec.v1/In", "msg.fixture.codec.v1/Out",
        Some(crate::TimingSupport::None));
    let error = prepare_registry(&mut declared, &BTreeSet::new(), &[], Some(vec![root.clone()])).err().unwrap();
    assert!(error.to_string().contains("timing_support must be 'required', found 'none'"), "{error}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_registry_holds_a_message_without_a_contract_only_when_it_was_announced() {
    const POSE: &str = "msg.core.spatial.v1/Pose";
    let announced = |messages: &[&str]| {
        let messages = messages.iter().map(|name| name.to_string()).collect();
        prepare_registry(&mut DeclaredSubsystem::default(), &messages, &[], Some(vec![])).unwrap().0
    };
    assert!(!announced(&[]).codecs.contains_key(POSE));
    assert!(announced(&[POSE]).codecs.contains_key(POSE));
}
