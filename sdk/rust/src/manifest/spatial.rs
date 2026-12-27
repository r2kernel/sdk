//! The spatial ports and mounts of a subsystem.
use serde_json::{json, Map, Value};

use super::contracts::{Contracts, SpecError};
use super::fields::{float_tuple, optional_mapping};
use super::interface::InterfaceSpec;
use super::model::{
    DeploymentManifest, ManifestError, ProvidedFramePort, SpatialDeclaration, SpatialMountDeclaration, SpatialPortDeclaration,
    SpatialPortReference, SubsystemManifest, SPATIAL_PARTICIPATION, SPATIAL_PORT_DIRECTIONS,
};
use super::ordered::OrderedMap;
use super::python::{self, flag, get, get_true, key_text, present, repr_text, text_field, text_field_or, Mapping};
use super::Result;
use crate::yaml::Tree;
use std::path::Path;
use std::rc::Rc;

/// Shorter rotations do not name a direction.
const MIN_ROTATION_NORM: f64 = 1e-9;

pub(super) fn parse_spatial_declaration(value: Option<&Tree>, manifest_path: &Path) -> Result<SpatialDeclaration> {
    let shown = manifest_path.display();
    let Some(value) = value else { return Ok(SpatialDeclaration::default()) };
    let spatial = python::as_mapping(value).ok_or_else(|| ManifestError::new(format!("spatial must be a mapping: {shown}")))?;
    let participation = text_field(spatial, "participation");
    if !SPATIAL_PARTICIPATION.contains(&participation.as_str()) {
        return Err(ManifestError::new(format!("spatial.participation must be one of {}: {shown}", SPATIAL_PARTICIPATION.join(", "))));
    }
    let raw_ports = match get_true(spatial, "ports") {
        None => &[],
        Some(ports) => python::as_mapping(ports).ok_or_else(|| ManifestError::new(format!("spatial.ports must be a mapping: {shown}")))?,
    };
    let mut ports = OrderedMap::new();
    for (key, port) in raw_ports {
        let name = key_text(key);
        let port = python::as_mapping(port).filter(|_| !name.is_empty())
            .ok_or_else(|| ManifestError::new(format!("spatial.ports contains an invalid port: {shown}")))?;
        ports.insert(name.clone(), parse_port(name, port)?);
    }
    let raw_mounts = match get_true(spatial, "mounts") {
        None => &[],
        Some(Tree::Sequence(mounts)) => mounts.as_slice(),
        Some(_) => return Err(ManifestError::new(format!("spatial.mounts must be a list: {shown}"))),
    };
    let mut mounts: Vec<SpatialMountDeclaration> = Vec::new();
    for (index, mount) in raw_mounts.iter().enumerate() {
        let mount = python::as_mapping(mount).ok_or_else(|| ManifestError::new(format!("spatial.mounts[{index}] must be a mapping")))?;
        let name = text_field_or(mount, "name", &format!("mount_{index}"));
        if name.is_empty() || mounts.iter().any(|known| known.name == name) {
            return Err(ManifestError::new(format!("spatial.mounts contains an empty or duplicate name: {}", repr_text(&name))));
        }
        mounts.push(parse_mount(name, mount)?);
    }
    let is_empty = ports.is_empty() && mounts.is_empty();
    if participation == "none" && !is_empty {
        return Err(ManifestError::new("spatial.participation none cannot declare ports or mounts"));
    }
    if participation == "required" && is_empty {
        return Err(ManifestError::new("spatial.participation required must declare at least one port or mount"));
    }
    Ok(SpatialDeclaration { participation, ports, mounts })
}

fn parse_port(name: String, port: &Mapping) -> Result<SpatialPortDeclaration> {
    let field_name = format!("spatial.ports.{name}");
    let direction = text_field(port, "direction");
    if !SPATIAL_PORT_DIRECTIONS.contains(&direction.as_str()) {
        return Err(ManifestError::new(format!("{field_name}.direction must be import or export")));
    }
    let semantic = text_field(port, "semantic");
    if semantic.is_empty() {
        return Err(ManifestError::new(format!("{field_name} must define semantic")));
    }
    let frame = Some(text_field(port, "frame")).filter(|frame| !frame.is_empty());
    let source = present(port, "source").map(|source| parse_port_reference(Some(source), &format!("{field_name}.source"))).transpose()?;
    match (&frame, &source) {
        (None, None) => Err(ManifestError::new(format!("{field_name} must define frame or source"))),
        (Some(_), Some(_)) => Err(ManifestError::new(format!("{field_name} cannot define both frame and source"))),
        _ => Ok(SpatialPortDeclaration { name, direction, semantic, frame, required: flag(port, "required", true), source }),
    }
}

fn parse_mount(name: String, mount: &Mapping) -> Result<SpatialMountDeclaration> {
    let field_name = format!("spatial.mounts.{name}");
    let parent = parse_port_reference(get(mount, "parent"), &format!("{field_name}.parent"))?;
    let child = parse_port_reference(get(mount, "child"), &format!("{field_name}.child"))?;
    let transform = optional_mapping(get(mount, "transform"), &format!("{field_name}.transform"))?;
    let translation = float_tuple(get(transform, "translation"), [0.0; 3], &format!("{field_name}.transform.translation"))?;
    let rotation_xyzw = float_tuple(get(transform, "rotation_xyzw"), [0.0, 0.0, 0.0, 1.0], &format!("{field_name}.transform.rotation_xyzw"))?;
    if rotation_xyzw.iter().map(|item| item * item).sum::<f64>().sqrt() < MIN_ROTATION_NORM {
        return Err(ManifestError::new(format!("{field_name} rotation quaternion must be non-zero")));
    }
    Ok(SpatialMountDeclaration { name, parent, child, translation, rotation_xyzw })
}

fn parse_port_reference(value: Option<&Tree>, field_name: &str) -> Result<SpatialPortReference> {
    let reference = value.and_then(python::as_mapping).ok_or_else(|| ManifestError::new(format!("{field_name} must be a mapping")))?;
    let (requirement, port) = (text_field(reference, "requirement"), text_field(reference, "port"));
    if requirement.is_empty() || port.is_empty() {
        return Err(ManifestError::new(format!("{field_name} must define requirement and port")));
    }
    Ok(SpatialPortReference { requirement, port })
}

/// The spatial ports that the components of a subsystem require.
pub(super) fn validate_subsystem_spatial_conformance(manifest: &SubsystemManifest, contracts: &Contracts) -> Result<()> {
    let name = &manifest.name;
    for declaration in manifest.provides.values() {
        if declaration.visibility != "public" || !declaration.contract.starts_with("component.") {
            continue;
        }
        let component = contracts.component(&declaration.contract)?;
        if !component.spatial_required {
            continue;
        }
        let id = &component.id;
        if manifest.spatial.participation != "required" {
            return Err(ManifestError::new(format!("Subsystem {name} implements {id}, which requires spatial participation")));
        }
        for (port, expected) in component.ports.iter().filter(|(_, port)| port.required) {
            let Some(actual) = manifest.spatial.ports.get(port) else {
                return Err(ManifestError::new(format!("Subsystem {name} is missing spatial port {} required by {id}", repr_text(port))));
            };
            if actual.direction != expected.direction {
                return Err(ManifestError::new(format!(
                    "Subsystem {name} spatial port {} direction {} does not match {id} direction {}",
                    repr_text(port), repr_text(&actual.direction), repr_text(&expected.direction))));
            }
        }
    }
    Ok(())
}

/// Published topic to the frame checks of the public APIs with the policy
/// `spatial_ports`. Each port must be an export with a literal frame, so that
/// the provider and its consumers read the frame from the same manifest.
pub(super) fn provided_frame_ports(manifest: &SubsystemManifest, contracts: &Contracts) -> Result<OrderedMap<String, Vec<ProvidedFramePort>>> {
    let mut checks: OrderedMap<String, Vec<ProvidedFramePort>> = OrderedMap::new();
    for (interface, declaration) in manifest.provides.iter().filter(|(_, declaration)| declaration.visibility == "public") {
        let contract = &declaration.contract;
        let apis = provided_api_contracts(contract, contracts).map_err(|error| ManifestError::new(format!(
            "Cannot inspect contract {} for provides.{interface}: {error}", repr_text(contract))))?;
        for api in apis {
            for (field, port) in api.frame_ports.iter() {
                let frame = provided_port_frame(manifest, &api.id, interface, field, port)?;
                let check = ProvidedFramePort { field: field.clone(), port: port.clone(), frame, contract: api.id.clone() };
                for topic in api.events("publish") {
                    let topic = checks.or_default(topic);
                    if !topic.contains(&check) {
                        topic.push(check.clone());
                    }
                }
            }
        }
    }
    Ok(checks)
}

/// The APIs a public contract provides. A missing one is reported elsewhere.
fn provided_api_contracts(contract: &str, contracts: &Contracts) -> Result<Vec<Rc<InterfaceSpec>>, SpecError> {
    let ids = if contract.starts_with("api.") {
        vec![contract.to_string()]
    } else if contract.starts_with("component.") {
        match contracts.component(contract) {
            Ok(component) => component.conformance_apis.clone(),
            Err(SpecError::Contract(_)) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        Vec::new()
    };
    ids.iter().map(|id| contracts.api(id)).filter(|api| !matches!(api, Err(SpecError::Contract(_)))).collect()
}

fn provided_port_frame(manifest: &SubsystemManifest, api: &str, interface: &str, field: &str, port_name: &str) -> Result<String> {
    let refuse = |rule: String| Err(ManifestError::new(format!(
        "Subsystem {} provides {api} through provides.{interface}; its frames.ports.{field} names spatial port {}, which {rule}",
        manifest.name, repr_text(port_name))));
    let Some(port) = manifest.spatial.ports.get(port_name) else {
        return refuse("the subsystem does not declare".into());
    };
    if port.direction != "export" {
        return refuse(format!("must be an export port, not {}", repr_text(&port.direction)));
    }
    match &port.frame {
        Some(frame) => Ok(frame.clone()),
        None => refuse("must declare a literal frame instead of a source alias".into()),
    }
}

/// The ports and mounts that refer to ports of bound subsystems.
pub(super) fn validate_deployment_spatial_topology(deployment: &DeploymentManifest) -> Result<()> {
    for subsystem in deployment.subsystems.values().filter(|subsystem| subsystem.spatial.participation != "none") {
        let name = &subsystem.name;
        for port in subsystem.spatial.ports.values() {
            let Some(source) = &port.source else { continue };
            let target = resolve_target_port(deployment, subsystem, source)?;
            // An alias keeps its direction; an import may also take an export.
            if target.direction != port.direction && !(port.direction == "import" && target.direction == "export") {
                return Err(ManifestError::new(format!(
                    "Spatial port {name}.{} cannot source {} port {}.{} as {}",
                    port.name, target.direction, source.requirement, source.port, port.direction)));
            }
        }
        for mount in &subsystem.spatial.mounts {
            let parent = resolve_target_port(deployment, subsystem, &mount.parent)?;
            let child = resolve_target_port(deployment, subsystem, &mount.child)?;
            if parent.direction != "export" {
                return Err(ManifestError::new(format!("Spatial mount {name}.{} parent must reference an export port", mount.name)));
            }
            if child.direction != "import" {
                return Err(ManifestError::new(format!("Spatial mount {name}.{} child must reference an import port", mount.name)));
            }
        }
    }
    Ok(())
}

fn resolve_target_port<'a>(
    deployment: &'a DeploymentManifest,
    owner: &SubsystemManifest,
    reference: &SpatialPortReference,
) -> Result<&'a SpatialPortDeclaration> {
    let SpatialPortReference { requirement, port } = reference;
    let bound = deployment.resolve(&owner.name, requirement, None)?;
    let target = deployment.subsystem(&bound.target_subsystem)?;
    target.spatial.ports.get(port).ok_or_else(|| ManifestError::new(format!(
        "Spatial reference {}.{requirement}.{port} targets {}, which does not declare that port", owner.name, target.name)))
}

pub(super) fn spatial_status(spatial: &SpatialDeclaration) -> Value {
    let reference = |reference: &SpatialPortReference| json!({"requirement": reference.requirement, "port": reference.port});
    let ports = spatial.ports.iter().map(|(name, port)| {
        let mut status = json!({"direction": port.direction, "semantic": port.semantic, "frame": port.frame, "required": port.required});
        if let Some(source) = &port.source {
            status["source"] = reference(source);
        }
        (name.clone(), status)
    }).collect::<Map<_, _>>();
    let mounts = spatial.mounts.iter().map(|mount| json!({
        "name": mount.name,
        "parent": reference(&mount.parent),
        "child": reference(&mount.child),
        "transform": {"translation": mount.translation, "rotation_xyzw": mount.rotation_xyzw},
    })).collect::<Vec<_>>();
    json!({"participation": spatial.participation, "ports": ports, "mounts": mounts})
}
