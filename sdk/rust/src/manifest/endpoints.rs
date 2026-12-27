//! The endpoints a subsystem registers, compared with its manifest, and the
//! status it reports.
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Map, Value};

use super::contracts::Contracts;
use super::loader::ManifestLoader;
use super::model::{
    unique, BindingReference, BoundInterface, DeploymentManifest, InterfaceDeclaration, ManifestError, RuntimeManifestIssue,
    SubsystemManifest,
};
use super::ordered::OrderedMap;
use super::policy::{control_specs, interface_endpoint_names};
use super::python::repr_text;
use super::spatial::spatial_status;
use super::Result;

const ENDPOINT_KINDS: [&str; 5] = ["procedures", "operations", "controls", "publishes", "subscribes"];

/// The names of the endpoints that are registered at runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RuntimeEndpoints {
    pub procedures: BTreeSet<String>,
    pub operations: BTreeSet<String>,
    pub controls: BTreeSet<String>,
    pub publishes: BTreeSet<String>,
    pub subscribes: BTreeSet<String>,
}

impl RuntimeEndpoints {
    /// In the order of [`ENDPOINT_KINDS`].
    fn by_kind(&self) -> [(&'static str, &BTreeSet<String>); 5] {
        let [procedures, operations, controls, publishes, subscribes] = ENDPOINT_KINDS;
        [
            (procedures, &self.procedures), (operations, &self.operations), (controls, &self.controls),
            (publishes, &self.publishes), (subscribes, &self.subscribes),
        ]
    }
}

impl ManifestLoader<'_> {
    pub fn allowed_runtime_endpoints(&self, subsystem: &SubsystemManifest) -> Result<OrderedMap<String, Vec<String>>> {
        let mut allowed = ENDPOINT_KINDS.map(|kind| (kind, Vec::new()));
        for (kind, names) in &mut allowed {
            for declaration in subsystem.provides.values() {
                names.extend(interface_endpoint_names(declaration, kind, &self.contracts)?);
            }
            let provider_kind = match *kind {
                "publishes" => "subscribes",
                "subscribes" => "publishes",
                _ => continue,
            };
            for declaration in subsystem.requires.values() {
                names.extend(interface_endpoint_names(declaration, provider_kind, &self.contracts)?);
            }
        }
        Ok(allowed.into_iter().map(|(kind, names)| (kind.to_string(), unique(names))).collect())
    }

    pub fn validate_runtime_endpoints(&self, subsystem: &SubsystemManifest, runtime: &RuntimeEndpoints) -> Result<Vec<RuntimeManifestIssue>> {
        let mut issues = Vec::new();
        let mut report = |interface: &str, kind: &str, endpoint: &str, message: String| issues.push(RuntimeManifestIssue {
            interface: interface.into(), endpoint_kind: kind.into(), endpoint: endpoint.into(), message,
        });
        for (interface, declaration) in subsystem.provides.iter() {
            for kind in declaration.endpoints.keys().filter(|kind| !ENDPOINT_KINDS.contains(&kind.as_str())) {
                report(interface, kind, "", format!("Unknown endpoint kind in manifest: {kind}"));
            }
            for (kind, registered) in runtime.by_kind() {
                for endpoint in interface_endpoint_names(declaration, kind, &self.contracts)? {
                    if !registered.contains(&endpoint) {
                        report(interface, kind, &endpoint,
                            format!("Manifest endpoint is not registered at runtime: {interface}.{kind}.{endpoint}"));
                    }
                }
            }
        }
        let allowed = self.allowed_runtime_endpoints(subsystem)?;
        for (kind, registered) in runtime.by_kind() {
            for endpoint in registered.iter().filter(|endpoint| !allowed.get(kind).is_some_and(|allowed| allowed.contains(endpoint))) {
                report("", kind, endpoint,
                    format!("Runtime endpoint is not declared by subsystem manifest or R2Kernel spec contract: {kind}.{endpoint}"));
            }
        }
        Ok(issues)
    }

    /// Refuses a raw Control `topic` unless an internal interface declares it
    /// and no contract or label gives it a message type.
    pub fn validate_raw_control(&self, subsystem: &SubsystemManifest, topic: &str) -> Result<()> {
        let refuse = |reason: &str| Err(ManifestError::new(format!("Raw Control {} {reason}", repr_text(topic))));
        let mut is_private = false;
        for (interface, declaration) in subsystem.provides.iter() {
            let is_listed = declaration.endpoints.get("controls").is_some_and(|topics| topics.iter().any(|known| known == topic));
            let mut specs = control_specs(&declaration.contract, &format!("provides.{interface}"), &self.contracts)?;
            specs.retain(|spec| spec.name == topic);
            if !is_listed && specs.is_empty() {
                continue;
            }
            let labels = ["request_type", "response_type"].map(|label| declaration.labels.get(label).map(String::as_str));
            if labels != [None; 2] && labels != [Some("bytes"); 2] {
                return refuse("contradicts declared request/response type labels");
            }
            if !specs.iter().all(|spec| spec.is_raw()) {
                return refuse("cannot replace a typed contract endpoint");
            }
            is_private |= declaration.visibility == "internal";
        }
        if is_private { Ok(()) } else { refuse("is not a declared private raw endpoint") }
    }

    pub fn subsystem_manifest_status_payload(
        &self,
        subsystem: &SubsystemManifest,
        deployment: Option<&DeploymentManifest>,
        launch_bindings: &BTreeMap<String, BindingReference>,
    ) -> Result<Value> {
        let name = &subsystem.name;
        let interfaces = |declarations: &OrderedMap<String, InterfaceDeclaration>| -> Result<Map<String, Value>> {
            declarations.iter().map(|(name, declaration)| Ok((name.clone(), interface_status(declaration, &self.contracts)?))).collect()
        };
        let exports = subsystem.exports.iter().map(|(name, export)| (name.clone(), json!({
            "contract": export.contract, "source": {"requirement": export.requirement}, "declarative": true,
        }))).collect::<Map<_, _>>();
        let mut payload = json!({
            "manifest": {
                "kind": subsystem.kind, "version": subsystem.version, "path": subsystem.path.to_string_lossy(), "name": name,
                "role": subsystem.role,
            },
            "interfaces": {"provides": interfaces(&subsystem.provides)?, "requires": interfaces(&subsystem.requires)?, "exports": exports},
            "spatial": spatial_status(&subsystem.spatial),
        });
        let mut bindings = Vec::new();
        let mut errors = Vec::new();
        for (requirement, declaration) in subsystem.requires.iter() {
            let resolved = match (launch_bindings.get(requirement), deployment) {
                (Some(target), _) => Ok(BoundInterface {
                    requirement: requirement.clone(),
                    target_subsystem: target.subsystem.clone(),
                    provider_interface: target.interface.clone(),
                    contract: declaration.contract.clone(),
                }),
                (None, Some(deployment)) => deployment.resolve(name, requirement, None).map_err(|error| error.to_string()),
                (None, None) => Err(format!("Required binding is missing: {name}.{requirement}")),
            };
            match resolved {
                Ok(bound) => bindings.push(json!({
                    "requirement": bound.requirement,
                    "source": format!("{name}.{}", bound.requirement),
                    "target": format!("{}.{}", bound.target_subsystem, bound.provider_interface),
                    "target_subsystem": bound.target_subsystem,
                    "provider_interface": bound.provider_interface,
                    "contract": bound.contract,
                })),
                Err(error) if declaration.required => errors.push(error),
                Err(_) => {}
            }
        }
        payload["bindings"] = bindings.into();
        if !errors.is_empty() {
            payload["binding_errors"] = errors.into();
        }
        Ok(payload)
    }
}

fn interface_status(declaration: &InterfaceDeclaration, contracts: &Contracts) -> Result<Value> {
    let mut endpoints = Map::new();
    for kind in ["controls", "procedures", "operations", "publishes", "subscribes"] {
        let names = interface_endpoint_names(declaration, kind, contracts)?;
        if !names.is_empty() {
            endpoints.insert(kind.into(), names.into());
        }
    }
    let labels = declaration.labels.iter().map(|(name, value)| (name.clone(), value.clone().into())).collect::<Map<_, _>>();
    Ok(json!({
        "contract": declaration.contract,
        "visibility": declaration.visibility,
        "required": declaration.required,
        "cardinality": declaration.cardinality,
        "labels": labels,
        "endpoints": endpoints,
    }))
}
