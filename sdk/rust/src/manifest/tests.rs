//! Manifest rules beside the shared cases of `parity_tests`.
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::json;

use super::library::SpecLibrary;
use super::test_support::{child_case, run_in_child, TestDirectory};
use super::*;

const TRANSFER: &str = "action.material.transfer.v1";

fn refusal<T: std::fmt::Debug>(result: Result<T>) -> String {
    result.unwrap_err().to_string()
}

fn load(directory: &TestDirectory, text: &str) -> Result<SubsystemManifest> {
    load_subsystem_manifest(directory.write("subsystem.yaml", text), None)
}

fn subsystem(name: &str, rest: &str) -> String {
    let role = name.split('.').next().unwrap();
    format!("kind: r2kernel.subsystem\nversion: 1\nsubsystem: {{name: {name}, role: {role}}}\n{rest}")
}

/// A robot cell: an App bound to a platform executor through a compound.
fn write_platform(directory: &TestDirectory, actions: &str, entry: &str) -> PathBuf {
    directory.write("app.yaml", &subsystem("app.main", &format!("requires:\n  platform: {{contract: api.platform.v1, actions: {actions}}}\n")));
    directory.write("cell.yaml", &subsystem("compound.cell", "\
requires: {executor: component.platform_executor.v1}
exports: {public: {contract: api.platform.v1, from: {requirement: executor}}}
"));
    directory.write("robot/subsystem.yaml", &subsystem("component.robot", "\
provides: {facade: component.platform_executor.v1}
platform: {catalog: catalog.yaml}
"));
    directory.write("robot/catalog.yaml", &format!("version: 1\nkind: platform_catalog\nentries: [{entry}]\n"));
    directory.write("deployment.yaml", "\
kind: r2kernel.deployment
version: 1
instances:
  main: {manifest: app.yaml}
  cell: {manifest: cell.yaml}
  robot: {manifest: robot/subsystem.yaml}
bindings:
  main.platform: cell.public
  cell.executor: {to: robot.facade}
")
}

#[test]
fn an_app_is_bound_to_a_platform_through_a_compound() {
    let directory = TestDirectory::new();
    let entry = format!("{{id: {TRANSFER}, provider: arm, resources: [arm, zone]}}");
    let path = write_platform(&directory, &format!("{{required: [{TRANSFER}], optional: [action.vendor.unknown.v1]}}"), &entry);
    let deployment = load_deployment_manifest(&path).unwrap();
    let bound = deployment.resolve("main", "platform", None).unwrap();
    assert_eq!((bound.target_subsystem.as_str(), bound.provider_interface.as_str()), ("robot", "facade"));

    // The hashes of the Python SDK for the same documents.
    let app = &deployment.subsystems.get("main").unwrap();
    assert_eq!(app.action_hashes.iter().collect::<Vec<_>>(), [(&TRANSFER.to_string(), &DEFINITION_HASH.to_string())]);
    assert_eq!(app.action_layout_hashes.get(TRANSFER).map(String::as_str), Some(LAYOUT_HASH));
    let robot = deployment.subsystems.get("robot").unwrap();
    let entry = robot.platform_catalog.get(TRANSFER).unwrap();
    assert_eq!((&entry["provider"], &entry["resources"]), (&json!("arm"), &json!(["arm", "zone"])));
    assert_eq!(entry["definition_hash"], DEFINITION_HASH);

    let path = write_platform(&directory, &format!("{{required: [{TRANSFER}]}}"), "{id: action.cell.mode.v1, provider: arm, resources: [arm]}");
    assert_eq!(refusal(load_deployment_manifest(path)), format!("main.platform: robot lacks required Action {TRANSFER}"));
}

#[test]
fn an_action_that_this_process_does_not_know_only_matters_to_its_bindings() {
    const NEWER: &str = "action.cell.mode.v2";
    let directory = TestDirectory::new();
    let offers = |id: &str| format!("{{id: {id}, provider: arm, resources: [arm]}}");
    let both = format!("{}, {}", offers(NEWER), offers(TRANSFER));

    // The App needs another Action, or could do without the unknown one.
    for actions in [format!("{{required: [{TRANSFER}]}}"), format!("{{required: [{TRANSFER}], optional: [{NEWER}]}}")] {
        let deployment = load_deployment_manifest(write_platform(&directory, &actions, &both)).unwrap();
        deployment.resolve("main", "platform", None).unwrap();
        let robot = deployment.subsystems.get("robot").unwrap();
        assert_eq!(robot.platform_catalog.keys().collect::<Vec<_>>(), [TRANSFER]);
        assert_eq!(unresolved_interface_warnings(&deployment),
            [format!("Deployment subsystem robot: this process does not know Action '{NEWER}', so it is ignored")]);
    }
    let path = write_platform(&directory, &format!("{{required: [{NEWER}]}}"), &both);
    assert_eq!(refusal(load_deployment_manifest(&path)), format!("main.platform: this process does not know required Action {NEWER} of main"));

    // An App that is not bound does not stop the others.
    let app = std::fs::read_to_string(directory.path().join("app.yaml")).unwrap();
    directory.write("app.yaml", &app.replace("api.platform.v1,", "api.platform.v1, required: false,"));
    let unbound = std::fs::read_to_string(&path).unwrap().replace("  main.platform: cell.public\n", "");
    let unbound = load_deployment_manifest(directory.write("deployment.yaml", &unbound)).unwrap();
    assert_eq!(unresolved_interface_warnings(&unbound).len(), 2);
    assert!(refusal(unbound.resolve("main", "platform", Some(&BindingReference::new("cell", "public")))).contains(NEWER));

    // Whoever loads its own manifest must know its Actions, and a broken document stays an error.
    assert!(refusal(load_subsystem_manifest(directory.path().join("robot/subsystem.yaml"), None)).contains(&format!("Unknown action: {NEWER}")));
    assert!(refusal(load_subsystem_manifest(directory.path().join("app.yaml"), None)).contains(&format!("unknown Action {NEWER}")));
    directory.write("robot/package.yaml", "contracts: {spec_roots: [spec]}\n");
    directory.write("robot/spec/actions/action/acme/lift/v1.yaml", "version: 1\nid: action.acme.lift.v1\nkind: action\n");
    let path = write_platform(&directory, &format!("{{required: [{TRANSFER}]}}"), &format!("{}, {}", offers("action.acme.lift.v1"), offers(TRANSFER)));
    assert!(refusal(load_deployment_manifest(path)).contains("cannot load platform contracts"));
}

const DEFINITION_HASH: &str = "c0d0902c4625fd2ad14aa08d6d5fd14d32d448b55d84f6e3c492d6561f3e8e14";
const LAYOUT_HASH: &str = "27d34c414a53159b0957e3bb46b2079da0eafec60bfa5a2224d2a9863225771c";

#[test]
fn packages_with_different_definitions_of_an_action_cannot_be_bound() {
    const ACTION: &str = "action.acme.move.v1";
    let directory = TestDirectory::new();
    let entry = format!("{{id: {ACTION}, provider: arm, resources: [arm]}}");
    write_platform(&directory, &format!("{{required: [{ACTION}]}}"), &entry);
    let app = directory.write("app/subsystem.yaml", &std::fs::read_to_string(directory.path().join("app.yaml")).unwrap());
    let deployment = std::fs::read_to_string(directory.path().join("deployment.yaml")).unwrap().replace("app.yaml", "app/subsystem.yaml");
    let deployment = directory.write("deployment.yaml", &deployment);
    let write_package = |package: &str, completion: &str, field: &str| {
        directory.write(&format!("{package}/package.yaml"), "contracts: {spec_roots: [spec]}\n");
        directory.write(&format!("{package}/spec/actions/action/acme/move/v1.yaml"), &format!("\
version: 1
id: {ACTION}
kind: action
type: task
description: Move an item.
effect: physical
input: msg.acme.move.v1/Input
result: msg.core.common.primitive.v1/Empty
feedback: msg.core.common.primitive.v1/Empty
semantics: {{preconditions: None., completion: {completion}, cancel: Stops.}}
"));
        directory.write(&format!("{package}/spec/messages/msg/acme/move/v1.yaml"), &format!("\
version: 1
id: msg.acme.move.v1
kind: message_set
messages:
  Input: {{fields: [{{name: rows, type: vector<Row>}}]}}
  Row: {{fields: [{{name: source, {field}}}]}}
"));
    };
    write_package("app", "Done.", "type: string");
    write_package("robot", "Accepted.", "type: string");
    assert_eq!(refusal(load_deployment_manifest(&deployment)), format!("main.platform: robot has an incompatible definition of {ACTION}"));
    write_package("robot", "Done.", "type: uint32");
    assert_eq!(refusal(load_deployment_manifest(&deployment)), format!("main.platform: robot has an incompatible payload for {ACTION}"));
    // A description has no effect on the payload.
    write_package("robot", "Done.", "type: string, description: A label");
    load_deployment_manifest(&deployment).unwrap();
    // The App finds the Action only through its package.
    std::fs::remove_file(directory.path().join("app/package.yaml")).unwrap();
    assert!(refusal(load_subsystem_manifest(app, None)).ends_with(&format!("unknown Action {ACTION} in requires.platform.actions.required")));
}

#[test]
fn a_repeated_key_cannot_hide_a_required_action() {
    let directory = TestDirectory::new();
    let manifest = subsystem("app.test", "\
requires:
  platform:
    contract: api.platform.v1
    actions:
      required: [action.cell.mode.v1]
      required: []
");
    assert_eq!(refusal(load(&directory, &manifest)), "Duplicate manifest key 'required' on line 9");
    // Other manifests keep the last value, as YAML readers do.
    let manifest = subsystem("component.test", "labels: 1\nlabels: 2\n");
    assert_eq!(load(&directory, &manifest).unwrap().name, "component.test");
}

#[test]
fn an_unresolved_interface_cannot_be_bound_later() {
    let directory = TestDirectory::new();
    directory.write("app.yaml", &subsystem("app.main", "requires: {objects: api.perception.query.v1}\n"));
    directory.write("localizer.yaml", &subsystem("component.localizer", "\
provides:
  objects: api.perception.query.v1
  map_state: api.acme.map_state.v1
"));
    let deployment = load_deployment_manifest(directory.write("deployment.yaml", "\
kind: r2kernel.deployment
version: 1
subsystems: {app.main: app.yaml, component.localizer: localizer.yaml}
bindings: {app.main.objects: component.localizer.objects}
")).unwrap();
    let localizer = deployment.subsystems.get("component.localizer").unwrap();
    assert_eq!(localizer.provides.get("map_state").unwrap().visibility, UNRESOLVED_VISIBILITY);
    assert_eq!(localizer.declared_apis(), ["api.perception.query.v1"]);
    let target = BindingReference::new("component.localizer", "map_state");
    let error = refusal(deployment.resolve("app.main", "objects", Some(&target)));
    assert!(error.starts_with("provides.map_state uses unknown public contract 'api.acme.map_state.v1'"), "{error}");
    assert_eq!(unresolved_interface_warnings(&deployment).len(), 1);
}

#[test]
fn runtime_endpoints_are_compared_with_the_manifest() {
    let directory = TestDirectory::new();
    let manifest = load(&directory, &subsystem("component.test", "\
provides:
  private:
    contract: acme.private.v1
    visibility: internal
    endpoints: {procedures: [get, set], publishes: state, unknown: [x]}
requires:
  odometry: api.locomotion.odometry.v1
")).unwrap();
    let allowed = ManifestLoader::new(&RuntimeLibrary).unwrap().allowed_runtime_endpoints(&manifest).unwrap();
    assert_eq!(allowed.keys().collect::<Vec<_>>(), ["procedures", "operations", "controls", "publishes", "subscribes"]);
    assert_eq!(allowed.get("procedures").unwrap(), &["get", "set"]);
    // The consumer subscribes to what the provider publishes.
    assert_eq!(allowed.get("subscribes").unwrap(), &["odometry"]);

    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let runtime = RuntimeEndpoints {
        procedures: names(&["get", "reset"]), publishes: names(&["state"]), subscribes: names(&["odometry"]), ..Default::default()
    };
    let issues = ManifestLoader::new(&RuntimeLibrary).unwrap().validate_runtime_endpoints(&manifest, &runtime).unwrap();
    assert_eq!(issues.iter().map(|issue| issue.message.as_str()).collect::<Vec<_>>(), [
        "Unknown endpoint kind in manifest: unknown",
        "Manifest endpoint is not registered at runtime: private.procedures.set",
        "Runtime endpoint is not declared by subsystem manifest or R2Kernel spec contract: procedures.reset",
    ]);
}

#[test]
fn the_status_names_bindings_and_missing_ones() {
    let directory = TestDirectory::new();
    let manifest = load(&directory, &subsystem("component.test", "\
requires:
  odometry: api.locomotion.odometry.v1
  velocity: api.locomotion.velocity.v1
  spare: {contract: api.locomotion.velocity.v1, required: false}
")).unwrap();
    let bindings = BTreeMap::from([("odometry".to_string(), BindingReference::new("component.base", "pose"))]);
    let status = ManifestLoader::new(&RuntimeLibrary).unwrap().subsystem_manifest_status_payload(&manifest, None, &bindings).unwrap();
    assert_eq!(status["bindings"], json!([{
        "requirement": "odometry", "source": "component.test.odometry", "target": "component.base.pose",
        "target_subsystem": "component.base", "provider_interface": "pose", "contract": "api.locomotion.odometry.v1",
    }]));
    assert_eq!(status["binding_errors"], json!(["Required binding is missing: component.test.velocity"]));
    assert_eq!(status["interfaces"]["requires"]["odometry"]["endpoints"], json!({"publishes": ["odometry"]}));
    assert_eq!(status["manifest"]["path"], json!(manifest.path));
}

#[test]
fn a_package_root_must_hold_the_manifest_and_its_spec_roots() {
    let directory = TestDirectory::new();
    let manifest = directory.write("package/subsystem.yaml", &subsystem("component.test", ""));
    let outside = directory.path().join("other");
    std::fs::create_dir(&outside).unwrap();
    assert_eq!(refusal(load_subsystem_manifest(&manifest, Some(&outside))),
        format!("Subsystem manifest must remain inside package directory: {}", manifest.display()));
    std::os::unix::fs::symlink(&outside, directory.path().join("package/escape")).unwrap();
    for (root, problem) in [
        ("''", "be a nonempty package-relative path without '..'"), ("../other", "be a nonempty package-relative path without '..'"),
        ("missing", "name an existing directory"), ("escape", "remain inside package directory"),
        ("subsystem.yaml", "name an existing directory"),
    ] {
        directory.write("package/package.yaml", &format!("contracts: {{spec_roots: [{root}]}}\n"));
        let error = refusal(load_subsystem_manifest(&manifest, None));
        assert!(error.contains("contracts.spec_roots") && error.contains(problem), "{root}: {error}");
    }
    for roots in ["spec", "[1]", "null"] {
        directory.write("package/package.yaml", &format!("contracts: {{spec_roots: {roots}}}\n"));
        assert_eq!(refusal(load_subsystem_manifest(&manifest, None)), "Package contracts.spec_roots must be a list of strings");
    }
}

const PRIVATE_API: &str = "spec/apis/api/vendor/private/v1.yaml";

/// A gateway package with an API of its own, which has one endpoint of `kind`.
fn write_gateway(directory: &TestDirectory, name: &str, kind: &str) {
    let label = if kind == "controls" { "topic" } else { "name" };
    let empty = "msg.core.common.primitive.v1/Empty";
    directory.write(&format!("{name}/package.yaml"), "contracts: {spec_roots: [spec]}\n");
    directory.write(&format!("{name}/{PRIVATE_API}"), &format!(
        "version: 1\nid: api.vendor.private.v1\nkind: api_contract\n{kind}: [{{{label}: set, request: {empty}, response: {empty}}}]\n"));
    directory.write(&format!("{name}/subsystem.yaml"), &subsystem("gateway.device", "provides: {io: api.vendor.private.v1}\n"));
}

/// The environment of a process that a launcher starts for the package `good`.
#[test]
fn a_package_is_read_with_its_own_contracts() {
    let Some(root) = child_case().map(PathBuf::from) else {
        let directory = TestDirectory::new();
        write_gateway(&directory, "good", "controls");
        write_gateway(&directory, "bad", "procedures");
        let root = directory.path().to_str().unwrap();
        return run_in_child("manifest::tests::a_package_is_read_with_its_own_contracts", root, |command| {
            let spec = directory.path().join("good/spec");
            command.env("R2KERNEL_CONTRACT_SPEC_ROOTS", &spec).env("R2KERNEL_SPEC_PATH", &spec);
        });
    };
    assert_eq!(caller_package_spec_roots().unwrap(), [root.join("good/spec")]);
    let load = |package: &str| load_subsystem_manifest(root.join(package).join("subsystem.yaml"), None);
    load("good").unwrap();
    // The same ID names another document in the other package.
    let error = refusal(load("bad"));
    assert!(error.ends_with("must declare at least one Control endpoint"), "{error}");
    std::fs::remove_file(root.join("bad").join(PRIVATE_API)).unwrap();
    let error = refusal(load("bad"));
    assert!(error.contains("uses unknown public contract 'api.vendor.private.v1'"), "{error}");
    // Without spec roots a package sees the contracts of the process.
    std::fs::write(root.join("bad/package.yaml"), "contracts: {spec_roots: []}\n").unwrap();
    load("bad").unwrap();
}

#[test]
fn a_shared_dictionary_serves_every_package() {
    if let Some(manifest) = child_case() {
        return drop(load_subsystem_manifest(manifest, None).unwrap());
    }
    for variable in ["R2KERNEL_SPEC_ROOT", "R2KERNEL_SPEC_PATH"] {
        let directory = TestDirectory::new();
        write_gateway(&directory, "gateway", "controls");
        let api = directory.path().join("gateway").join(PRIVATE_API);
        directory.write("shared/apis/api/vendor/private/v1.yaml", &std::fs::read_to_string(&api).unwrap());
        std::fs::remove_file(api).unwrap();
        let manifest = directory.path().join("gateway/subsystem.yaml");
        run_in_child("manifest::tests::a_shared_dictionary_serves_every_package", manifest.to_str().unwrap(), |command| {
            // These roots belong to the package that was started, so they do not count.
            command.env("R2KERNEL_CONTRACT_SPEC_ROOTS", directory.path().join("gateway/spec"));
            command.env(variable, directory.path().join("shared"));
        });
    }
}

/// Stands in for the runtime library and knows one API.
struct OneApi;

impl SpecLibrary for OneApi {
    fn standard_text(&self, relative_path: &str) -> Result<Option<String>, String> {
        let text = "version: 1\nid: api.one.v1\nkind: api_contract\nprocedures: [{name: get, request: msg.one.v1/Empty, response: msg.one.v1/Empty, timing_support: none}]\n";
        Ok((relative_path == "apis/api/one/v1.yaml").then(|| text.into()))
    }

    fn check_spec_root(&self, _root: &Path) -> Result<(), String> {
        Err("refused".into())
    }
}

#[test]
fn another_library_can_serve_the_contracts() {
    let directory = TestDirectory::new();
    let loader = ManifestLoader::new(&OneApi).unwrap();
    let path = directory.write("package/subsystem.yaml", &subsystem("component.test", "provides: {one: api.one.v1}\n"));
    let manifest = loader.load_subsystem_manifest(&path, None).unwrap();
    assert_eq!(loader.allowed_runtime_endpoints(&manifest).unwrap().get("procedures").unwrap(), &["get"]);
    directory.write("package/package.yaml", "contracts: {spec_roots: [spec]}\n");
    std::fs::create_dir(directory.path().join("package/spec")).unwrap();
    let error = refusal(loader.load_subsystem_manifest(&path, None));
    assert!(error.ends_with("the runtime core refuses this spec root when it prepares the codecs (refused)"), "{error}");
}

#[test]
fn a_manifest_error_becomes_an_sdk_error() {
    let error = crate::Error::from(refusal_error());
    assert_eq!(error, crate::Error::Manifest("Deployment does not declare subsystem: x".into()));
}

fn refusal_error() -> ManifestError {
    let directory = TestDirectory::new();
    let path = directory.write("deployment.yaml", "kind: r2kernel.deployment\n");
    load_deployment_manifest(path).unwrap().resolve("x", "y", None).unwrap_err()
}
