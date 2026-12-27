//! Robot platforms: their slots, and how a deployment fills them.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::contracts::{reject_capability_contract, Contracts};
use super::fields::to_json;
use super::model::{
    reject_unresolved, DeploymentInstance, DeploymentManifest, ManifestError, RobotPlatformManifest, RobotPlatformSlot,
    ROBOT_PLATFORM_ROLES,
};
use super::ordered::OrderedMap;
use super::policy::{control_endpoints, is_known_public_contract};
use super::python::{self, flag, key_text, repr_text, text_field};
use super::Result;
use crate::yaml::Tree;

fn refuse<T>(message: String) -> Result<T> {
    Err(ManifestError::new(message))
}

pub(super) fn parse_robot_platform_slots(value: Option<&Tree>, path: &Path, contracts: &Contracts) -> Result<OrderedMap<String, RobotPlatformSlot>> {
    let shown = path.display();
    let mut slots = OrderedMap::new();
    let Some(value) = value.filter(|value| python::truthy(value)) else { return Ok(slots) };
    for (key, slot) in python::as_mapping(value).ok_or_else(|| ManifestError::new(format!("Robot slots must be a mapping: {shown}")))? {
        let name = key_text(key);
        if name.is_empty() {
            return refuse(format!("Robot slot key is empty: {shown}"));
        }
        let Some(slot) = python::as_mapping(slot) else {
            return refuse(format!("Robot slot {name} must be a mapping: {shown}"));
        };
        let role = text_field(slot, "role");
        if !ROBOT_PLATFORM_ROLES.contains(&role.as_str()) {
            return refuse(format!(
                "Robot slot {name} has unsupported role {}; robot slots must be one of {}", repr_text(&role), ROBOT_PLATFORM_ROLES.join(", ")));
        }
        let contract = Some(text_field(slot, "contract")).filter(|contract| !contract.is_empty());
        if let Some(contract) = &contract {
            reject_capability_contract(contract, &format!("Robot slot {name} contract"))?;
            if !is_known_public_contract(contract, contracts)? {
                return refuse(format!(
                    "Robot slot {name} uses unknown public contract {}; robot slots must reference R2Kernel spec contracts \
                     (component.* or api.*). Keep private/tutorial wiring inside subsystem bindings.", repr_text(contract)));
            }
        }
        let mut metadata = to_json(slot);
        metadata.retain(|key, _| !["role", "contract", "part", "required"].contains(&key.as_str()));
        let part = Some(text_field(slot, "part")).filter(|part| !part.is_empty());
        slots.insert(name.clone(), RobotPlatformSlot { name, role, contract, part, required: flag(slot, "required", true), metadata });
    }
    Ok(slots)
}

/// Refuses two requirements of one subsystem that are bound to the same
/// interface with Control endpoints: the sender and that interface would not
/// identify one group.
pub(super) fn validate_control_binding_group_identity(deployment: &DeploymentManifest, contracts: &Contracts) -> Result<()> {
    let mut seen = HashMap::new();
    for source in deployment.bindings.keys() {
        let resolved = deployment.resolve(&source.subsystem, &source.interface, None)?;
        let interface = resolved.provider_interface;
        let Some(declaration) = deployment.subsystem(&resolved.target_subsystem)?.provides.get(&interface) else { continue };
        let target = format!("{}.{interface}", resolved.target_subsystem);
        let group = (&source.subsystem, resolved.target_subsystem, interface.clone());
        let Some(previous) = seen.get(&group) else {
            seen.insert(group, source);
            continue;
        };
        let has_controls = declaration.endpoints.get("controls").is_some_and(|controls| !controls.is_empty())
            || !control_endpoints(&declaration.contract, &format!("provides.{interface}"), contracts)?.is_empty();
        if has_controls {
            return refuse(format!(
                "Ambiguous Control binding group identity: {} and {} both bind to {target}; \
                 a source subsystem may bind only one requirement to a Control provider interface", previous.format(), source.format()));
        }
    }
    Ok(())
}

/// The robot, the application and the instances must fit together.
pub(super) fn validate_deployment_platform_application(deployment: &DeploymentManifest) -> Result<()> {
    let shown = deployment.path.display();
    if let Some(application) = &deployment.application {
        if deployment.robot.is_none() {
            return refuse(format!("Deployment {shown} declares an application but no robot manifest"));
        }
        if let Some(path) = &application.subsystem_manifest {
            if !deployment.subsystems.values().any(|subsystem| subsystem.path == *path && subsystem.role == "app") {
                return refuse(format!(
                    "Deployment {shown} declares application {} but does not include its application subsystem manifest: {}",
                    repr_text(&application.name), path.display()));
            }
        }
    }
    let Some(robot) = &deployment.robot else {
        let mut instances = deployment.instances.values()
            .filter(|instance| !instance.slots.is_empty()).map(|instance| instance.name.as_str()).collect::<Vec<_>>();
        instances.sort_unstable();
        return match instances.as_slice() {
            [] => Ok(()),
            names => refuse(format!("Deployment instances with `slots` require a robot manifest: {}", names.join(", "))),
        };
    };
    validate_slot_assignments(deployment, robot)?;
    if let Some(application) = &deployment.application {
        let missing = application.required_robot_platforms.iter()
            .filter(|platform| !robot.platforms.contains(platform)).map(String::as_str).collect::<Vec<_>>();
        if !missing.is_empty() {
            return refuse(format!(
                "Application {} requires robot profile(s) {}, but robot {} does not provide them",
                application.name, missing.join(", "), robot.name));
        }
    }
    Ok(())
}

fn validate_slot_assignments(deployment: &DeploymentManifest, robot: &RobotPlatformManifest) -> Result<()> {
    let mut assigned = HashSet::new();
    for instance in deployment.instances.values() {
        let (name, role) = (&instance.name, instance.manifest.role.as_str());
        if instance.slots.is_empty() {
            if !matches!(role, "app" | "compound") && instance.launch == "managed" {
                return refuse(format!("Deployment instance {name} is a managed robot subsystem but is not assigned to any robot slot"));
            }
            continue;
        }
        if role == "app" {
            return refuse(format!("Deployment instance {name} is an app and cannot fill robot slots"));
        }
        for (slot, interface) in instance.slots.iter() {
            if !assigned.insert(slot) {
                return refuse(format!("Robot slot {} is assigned more than once", repr_text(slot)));
            }
            validate_slot_assignment(robot, instance, slot, interface)?;
        }
    }
    let mut missing = robot.slots.values()
        .filter(|slot| slot.required && !assigned.contains(&slot.name)).map(|slot| slot.name.as_str()).collect::<Vec<_>>();
    missing.sort_unstable();
    if missing.is_empty() {
        return Ok(());
    }
    refuse(format!("Deployment is missing required robot slot instance(s): {}", missing.join(", ")))
}

fn validate_slot_assignment(robot: &RobotPlatformManifest, instance: &DeploymentInstance, slot_name: &str, interface: &str) -> Result<()> {
    let name = &instance.name;
    let Some(slot) = robot.slots.get(slot_name) else {
        return refuse(format!("Deployment instance {name} references unknown robot slot {}", repr_text(slot_name)));
    };
    if instance.manifest.role != slot.role {
        return refuse(format!(
            "Deployment instance {name} role {} does not match robot slot {slot_name} role {}",
            repr_text(&instance.manifest.role), repr_text(&slot.role)));
    }
    let subject = format!("Deployment instance {name} slot {}", repr_text(slot_name));
    let shown = repr_text(interface);
    let Some(provided) = instance.manifest.provides.get(interface) else {
        return refuse(format!("{subject} references missing provided interface {shown}"));
    };
    reject_unresolved(provided, &format!("provides.{interface}"))?;
    if provided.visibility != "public" {
        return refuse(format!(
            "{subject} uses interface {shown} with visibility {}; robot slots require public interfaces", provided.visibility));
    }
    match &slot.contract {
        Some(contract) if *contract != provided.contract => refuse(format!(
            "{subject} requires contract {contract}, but interface {shown} provides {}", provided.contract)),
        _ => Ok(()),
    }
}
