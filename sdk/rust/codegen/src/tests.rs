//! Packages with their own spec files, compared with the runtime library.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use r2kernel::dictionary;

use crate::dictionary::Dictionary;
use crate::standard::{generated_files, Standard};

/// A spec directory that is removed after the test.
struct Spec(PathBuf);

impl Spec {
    fn new(files: &[(&str, &str)]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("r2kernel-build-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for (path, text) in files {
            let file = root.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        Self(root)
    }

    /// The message set `msg.acme.a.v1` with these messages.
    fn of(messages: &str) -> Self {
        Self::new(&[("messages/msg/acme/a/v1.yaml", &set("msg.acme.a.v1", messages))])
    }

    fn error(&self) -> String {
        let error = crate::messages(&self.0).source().expect_err("the generator accepts the files").to_string();
        error.replace(&format!("{}/", self.0.display()), "")
    }

    fn runtime(&self, reference: &str) -> Result<String, String> {
        fingerprint(std::slice::from_ref(&self.0), reference)
    }
}

/// As the runtime library computes it.
fn fingerprint(roots: &[PathBuf], reference: &str) -> Result<String, String> {
    dictionary::codec(roots, reference).and_then(|codec| codec.fingerprint()).map_err(|error| error.to_string())
}

impl Drop for Spec {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn set(id: &str, messages: &str) -> String {
    format!("version: 1\nid: {id}\nkind: message_set\n{messages}")
}

/// The fingerprints of all messages in `roots`, each equal to the runtime's.
fn checked_fingerprints(roots: &[PathBuf]) -> BTreeMap<String, String> {
    let dictionary = Dictionary::read(roots, Some(Standard::shipped().unwrap())).unwrap();
    let mut result = BTreeMap::new();
    for set in dictionary.sets.iter().filter(|set| !set.standard) {
        for message in &set.messages {
            let reference = format!("{}/{}", set.id, message.name);
            assert_eq!(Ok(&message.fingerprint), fingerprint(roots, &reference).as_ref(), "{reference}");
            result.insert(reference, message.fingerprint.clone());
        }
    }
    result
}

fn sdk() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

#[test]
fn the_test_package_has_the_fingerprints_of_the_runtime() {
    let fingerprints = checked_fingerprints(&[sdk().join("testdata/vendor/spec")]);
    assert!(fingerprints.contains_key("api.acme.gripper.v1/GraspArgs2"));
    assert!(fingerprints.contains_key("msg.acme.shapes.v1/Shape"));
}

#[test]
fn generated_files_are_current() {
    let spec = sdk().join("../../spec");
    if !spec.exists() {
        eprintln!("skipped: only the repository has the standard spec directory");
        return;
    }
    for (path, text) in generated_files(&spec, &sdk()).unwrap() {
        let file = sdk().join(&path);
        let current = std::fs::read_to_string(&file).unwrap_or_default();
        assert!(current == text, "{} is out of date; run r2kernel-standard-messages", path.display());
    }
}

#[test]
fn several_spec_directories_and_their_defaults_are_used() {
    let shared = Spec::new(&[(
        "messages/msg/shared/unit/v2.yaml",
        &set("msg.shared.unit.v2", "messages: {Speed: {fields: [{name: \"m/s \u{c18d}\u{b3c4}\", type: float32}]}}"),
    )]);
    let text = "messages: {A: {fields: [{name: speed, type: msg.shared.unit/Speed}, {name: \"\\\"q\\\"\\\\\", type: bool}]}}";
    let own = Spec::new(&[
        ("messages/msg/acme/a/v1.yaml", &set("msg.acme.a.v1", text)),
        ("defaults.yaml", "namespaces: {msg.shared.unit: v2}\n"),
    ]);
    let roots = [own.0.clone(), shared.0.clone()];
    assert_eq!(checked_fingerprints(&roots).len(), 2);
    let source = crate::messages(&own.0).uses(&shared.0).source().unwrap();
    assert!(source.contains("pub speed: super::super::super::shared::unit::v2::Speed,"), "{source}");
    assert!(source.contains("pub m_s_\u{c18d}\u{b3c4}: f32,"), "{source}");
    // Without the other directory, the error says what is missing.
    assert_eq!(
        own.error(),
        "messages/msg/acme/a/v1.yaml: message A, field speed: unknown message `msg.shared.unit.v2/Speed`"
    );
}

#[test]
fn an_empty_message_may_leave_its_list_empty() {
    let spec = Spec::of("messages:\n  A:\n    fields:\n");
    assert_eq!(checked_fingerprints(std::slice::from_ref(&spec.0)).len(), 1);
}

#[test]
fn a_copy_of_a_standard_message_set_uses_the_type_of_the_sdk() {
    let standard = Standard::shipped().unwrap();
    let control = standard.sets.iter().find(|set| set.id == "msg.control.v1").unwrap();
    let mut messages = String::from("messages:\n");
    for message in &control.messages {
        messages.push_str(&format!("  {}:\n    fields:\n", message.name));
        for field in &message.fields {
            let (name, kind, optional) = (&field.name, &field.kind, field.optional);
            messages.push_str(&format!("    - {{name: {name}, type: '{kind}', optional: {optional}}}\n"));
        }
    }
    let path = "messages/msg/control/v1.yaml";
    let copy = Spec::new(&[(path, &set("msg.control.v1", &messages))]);
    assert!(!crate::messages(&copy.0).source().unwrap().contains("pub mod"));
    let changed = Spec::new(&[(path, &set("msg.control.v1", &messages.replacen("int64", "int32", 1)))]);
    assert_eq!(changed.error(), format!("{path}: msg.control.v1 differs from the standard definition with this ID"));
}

/// Definitions that the generator and the runtime refuse.
#[test]
fn wrong_definitions_are_refused_with_their_place() {
    for (messages, expected) in [
        ("messages: {A: {fields: [{name: x, type: flaot32}]}}",
            "message A, field x: unknown type `flaot32`; expected a built-in type, a message of this file or <namespace>/<message>"),
        ("messages: {A: {fields: [{name: x, type: msg.acme.b/B}]}}",
            "message A, field x: the version of `msg.acme.b` is missing; add `msg.acme.b: v1` to `imports`"),
        ("imports: {msg.acme.b: v1}\nmessages: {A: {fields: [{name: x, type: msg.acme.b/B}]}}",
            "message A, field x: unknown message `msg.acme.b.v1/B`"),
        ("messages: {A: {fields: [{name: x, type: msg.control.v1/Nothing}]}}",
            "message A, field x: unknown message `msg.control.v1/Nothing`"),
        ("messages: {A: {fields: [{name: x, type: B}]}, B: {fields: [{name: y, type: vector<A>}]}}",
            "message B, field y: a message cannot contain itself: msg.acme.a.v1/A -> msg.acme.a.v1/B -> msg.acme.a.v1/A"),
        ("messages: {A: {fields: [{name: x, type: 'vector<vector<bool>>'}]}}",
            "message A, field x: `vector<vector<bool>>` nests a list in a list; put the inner list in a message of its own"),
        ("messages: {A: {fields: [{name: x, type: 'bool_array_array'}]}}",
            "message A, field x: `bool_array_array` nests a list in a list; put the inner list in a message of its own"),
        ("messages: {A: {fields: [{name: x, type: vector<bytes>}]}}",
            "message A, field x: a list of bytes is not supported; put the bytes in a message of its own"),
        ("messages: {A: {fields: [{name: x, type: 'array<string, 3>'}]}}",
            "message A, field x: `array<string, 3>`: an array of fixed length holds only numbers or bool; use vector<T>"),
        ("messages: {A: {fields: [{name: x, type: 'array<bool, 0>'}]}}",
            "message A, field x: the length of `array<bool, 0>` must be a positive number"),
        ("messages: {A: {fields: [{name: x, type: array<bool>}]}}",
            "message A, field x: `array<bool>` needs a length: array<T, N>"),
        ("messages: {A: {fields: [{name: x, type: bool}, {name: x, type: bool}]}}",
            "message A, field x: the field is declared twice"),
        ("messages: {A: {fields: [{name: x, type: bool, optional: maybe}]}}",
            "message A, field x: `optional` must be true or false"),
        ("messages: {A: {fields: [{type: bool}]}}",
            "message A: field number 1 has no `name`; a name such as no or 1 needs quotes"),
        ("messages: {A: {fields: [{name: x}]}}", "message A, field x: the `type` is missing"),
        ("messages: {A: {fields: 3}}", "message A: `fields` must be a list"),
        ("messages: {A: {}}", "message A: `fields` must be a list"),
        ("messages: [A]", "`messages` must map names to messages"),
        ("imports: [msg.control]\nmessages: {A: {fields: []}}", "`imports` must map namespaces to versions"),
        ("messages: {A: {fields: [", "while parsing a node, did not find expected node content at byte 71 line 5 column 1"),
    ] {
        let spec = Spec::of(messages);
        assert_eq!(spec.error(), format!("messages/msg/acme/a/v1.yaml: {expected}"));
        assert!(spec.runtime("msg.acme.a.v1/A").is_err(), "the runtime accepts {messages}");
    }
}

/// Files that are wrong as a whole; the runtime refuses them as well.
#[test]
fn wrong_files_are_refused() {
    let messages = "messages: {A: {fields: []}}";
    let good = set("msg.acme.a.v1", messages);
    for (path, text, expected) in [
        ("messages/msg/acme/b/v1.yaml", good.clone(),
            "`id` is msg.acme.a.v1, but a document at this path must have the ID msg.acme.b.v1"),
        ("messages/msg/acme/a/v1.yaml", format!("version: 1\nkind: message_set\n{messages}"),
            "`id` is missing; it must be msg.acme.a.v1"),
        ("messages/msg/acme/a/v1.yaml", good.replace("message_set", "messages"), "`kind` must be message_set"),
        ("messages/msg/acme/a/v1.yaml", good.replace("version: 1", "version: 2"), "`version` must be 1"),
        ("messages/msg/acme/a/v1.yaml", format!("namespace: x\n{good}"),
            "`namespace` is an old header; use `version`, `id` and `kind`"),
        ("messages/msg/acme.a/v1.yaml", good.clone(),
            "the path must be <messages or apis>/<kind>/<vendor>/.../<version>.yaml, without other dots"),
        ("messages/msg/acme/a/v1.yaml", "- 1\n".into(), "expected a mapping"),
        ("messages/msg/acme/a/v1.yaml", String::new(), "expected a mapping"),
        ("defaults.yaml", "namespaces: [a]\n".into(), "`namespaces` must map namespaces to versions"),
        ("defaults.yaml", "kind: other\nnamespaces: {}\n".into(), "`kind` must be namespace_defaults"),
    ] {
        let spec = Spec::new(&[(path, &text)]);
        assert_eq!(spec.error(), format!("{path}: {expected}"));
        assert!(spec.runtime("msg.acme.a.v1/A").is_err(), "the runtime accepts {path}: {text}");
    }
    let absent = std::env::temp_dir().join("r2kernel-build-no-such-directory");
    let error = crate::messages(&absent).source().unwrap_err().to_string();
    assert_eq!(error, format!("{}: there is no such spec directory", absent.display()));
}

/// Definitions that the runtime can use, but not a Rust program or a package.
#[test]
fn definitions_without_a_clear_rust_type_are_refused() {
    for (messages, expected) in [
        ("messages: {A: {fields: [{name: max-speed, type: bool}, {name: max_speed, type: bool}]}}",
            "message A, field max_speed: the fields `max-speed` and `max_speed` both get the Rust name `max_speed`; rename one"),
        ("messages: {A: {fields: []}, a-b: {fields: []}, a_b: {fields: []}}",
            "message a_b: the messages `a-b` and `a_b` both get the Rust name `a_b`; rename one"),
        ("messages:\n  A: {fields: []}\n  A: {fields: [{name: x, type: bool}]}", "line 6: the key `A` is repeated"),
        ("messages:\n  A: {fields: []}\n  on: {fields: []}", "line 6: YAML does not read the name on as text; quote it"),
        ("messages: {A: {fields: []}, float32: {fields: []}}", "message float32: this is the name of a built-in type"),
        ("messages: {A: {fields: [{name: ' x', type: bool}]}}", "message A, field  x: the name is empty or has spaces around it"),
        ("imports: {msg.control: 1}\nmessages: {A: {fields: []}}", "`imports`: the version of `msg.control` must look like v1"),
        ("imports: {msg.control.v1: v1}\nmessages: {A: {fields: []}}", "`imports`: write `msg.control.v1` without its version"),
    ] {
        let spec = Spec::of(messages);
        assert_eq!(spec.error(), format!("messages/msg/acme/a/v1.yaml: {expected}"));
        assert!(spec.runtime("msg.acme.a.v1/A").is_ok(), "the runtime refuses {messages}");
    }
    let one = "messages: {b: {fields: []}}";
    let two = "messages: {B: {fields: []}}";
    for (files, expected) in [
        ([("messages/msg/acme/a-b/v1.yaml", "msg.acme.a-b.v1", one), ("messages/msg/acme/a_b/v1.yaml", "msg.acme.a_b.v1", two)],
            "messages/msg/acme/a_b/v1.yaml: the namespace segments `a-b` and `a_b` both get the Rust name `a_b`; rename one"),
        ([("messages/msg/acme/v1.yaml", "msg.acme.v1", one), ("messages/msg/acme/v1/b/v1.yaml", "msg.acme.v1.b.v1", two)],
            "messages/msg/acme/v1.yaml: message b: the message and the namespace segment `b` and `b` both get the Rust name `b`; rename one"),
        ([("messages/msg/sensor/acme/v1.yaml", "msg.sensor.acme.v1", one), ("messages/msg/acme/v1.yaml", "msg.acme.v1", two)],
            "messages/msg/sensor/acme/v1.yaml: `msg.sensor` belongs to the standard dictionary; use your own segment, such as msg.acme.sensor.acme.v1"),
    ] {
        let texts = files.map(|(path, id, messages)| (path, set(id, messages)));
        let spec = Spec::new(&texts.each_ref().map(|(path, text)| (*path, text.as_str())));
        assert_eq!(spec.error(), expected);
        assert!(spec.runtime(&format!("{}/b", files[0].1)).is_ok(), "the runtime refuses {}", files[0].0);
    }
    // Two directories with different documents of one ID.
    let first = Spec::of(one);
    let second = Spec::of(two);
    let error = crate::messages(&first.0).uses(&second.0).source().unwrap_err().to_string();
    assert!(error.contains("another definition of this document is in"), "{error}");
}

#[test]
fn argument_messages_of_contracts_are_checked() {
    let path = "apis/api/acme/a/v1.yaml";
    let contract = |body: &str| format!("version: 1\nid: api.acme.a.v1\nkind: api_contract\n{body}");
    for (body, expected) in [
        ("controls: [{topic: go, args: [{name: x, type: Missing}]}]",
            "message GoArgs, field x: unknown type `Missing`; expected a built-in type, a message of this file or <namespace>/<message>"),
        ("procedures: [{args: [{name: x, type: bool}]}]", "an entry of `procedures` has no `name`"),
        ("operations: [{name: go, args: 3}]", "`args` in `operations` must be a list"),
    ] {
        let spec = Spec::new(&[(path, &contract(body))]);
        assert_eq!(spec.error(), format!("{path}: {expected}"));
        assert!(spec.runtime("api.acme.a.v1/GoArgs").is_err(), "the runtime accepts {body}");
    }
    let spec = Spec::new(&[(path, &contract("controls: [{topic: go, request: bool, args: [{name: x, type: bool}]}]"))]);
    assert_eq!(spec.error(), format!("{path}: Control `go` has both `request` and `args`"));
    // Contracts without messages of their own need no types.
    let spec = Spec::new(&[(path, &contract("events: [{topic: state, type: msg.control/ControlCycle}]"))]);
    assert!(!crate::messages(&spec.0).source().unwrap().contains("pub mod"));
}

#[test]
fn hostile_nesting_ends_with_an_error() {
    let chain = |length: usize| {
        let mut text = String::from("messages:\n");
        for index in 0..length {
            let kind = if index + 1 == length { "bool".into() } else { format!("M{}", index + 1) };
            text.push_str(&format!("  M{index}: {{fields: [{{name: x, type: {kind}}}]}}\n"));
        }
        Spec::of(&text)
    };
    for (length, accepted) in [(30, true), (128, true), (129, false), (5000, false)] {
        let spec = chain(length);
        let source = crate::messages(&spec.0).source();
        assert_eq!(source.is_ok(), accepted, "{length}: {source:?}");
        // The runtime accepts 128 as well, but this SDK cannot read its description.
        if length != 128 {
            assert_eq!(spec.runtime("msg.acme.a.v1/M0").is_ok(), accepted, "{length}");
        }
    }
    assert!(chain(129).error().ends_with("messages are nested deeper than 128 levels"));
    // Each message holds the next one twice.
    let mut text = String::from("messages:\n  M16: {fields: []}\n");
    for index in (0..16).rev() {
        let next = index + 1;
        text.push_str(&format!("  M{index}: {{fields: [{{name: x, type: M{next}}}, {{name: y, type: M{next}}}]}}\n"));
    }
    let spec = Spec::of(&text);
    assert!(spec.error().ends_with("the message has more than 65536 fields, those of nested messages included"));
    assert!(spec.runtime("msg.acme.a.v1/M0").is_err() && spec.runtime("msg.acme.a.v1/M9").is_ok());
}
