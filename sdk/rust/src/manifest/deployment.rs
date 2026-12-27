//! Reading a deployment with everything it names.
use std::path::{Path, PathBuf};

use super::fields::{load_yaml_mapping, string_mapping};
use super::loader::ManifestLoader;
use super::model::{
    BindingReference, BoundInterface, DeploymentInstance, DeploymentManifest, ManifestError, SubsystemManifest,
    DEPLOYMENT_LAUNCH_MODES, UNRESOLVED_VISIBILITY,
};
use super::ordered::OrderedMap;
use super::paths::{expand_user, package_relative_path, parent, resolve};
use super::platform::{validate_control_binding_group_identity, validate_deployment_platform_application};
use super::python::{self, get, get_true, key_text, present, repr_text, text_field, text_field_or, Mapping};
use super::spatial::validate_deployment_spatial_topology;
use super::Result;
use crate::yaml::Tree;

const DEPLOYMENT_KIND: &str = "r2kernel.deployment";
const DEFAULT_SUBSYSTEM_MANIFEST: &str = "subsystem.yaml";

fn refuse<T>(message: String) -> Result<T> {
    Err(ManifestError::new(message))
}

impl ManifestLoader<'_> {
    pub fn load_deployment_manifest(&self, path: &Path) -> Result<DeploymentManifest> {
        let path = resolve(&expand_user(path)?)?;
        let document = load_yaml_mapping(&path, "deployment manifest")?.entries;
        let shown = path.display();
        let kind = text_field(&document, "kind");
        if kind != DEPLOYMENT_KIND {
            return refuse(format!("Deployment manifest kind must be '{DEPLOYMENT_KIND}': {shown}"));
        }
        let version = python::version(&document)?;
        let directory = parent(&path);
        let robot = optional_manifest_ref(present(&document, "robot"), "deployment.robot")?
            .map(|file| self.load_robot_platform_manifest(&directory.join(file))).transpose()?;
        let application = optional_manifest_ref(present(&document, "application"), "deployment.application")?
            .map(|file| self.load_application(&resolve(&directory.join(file))?, true)).transpose()?;

        let mut subsystems = OrderedMap::new();
        for (key, entry) in section(&document, "subsystems", &path)? {
            let file = resolve(&directory.join(subsystem_manifest_ref(entry)?))?;
            let subsystem = self.load_package_subsystem_manifest(&file, None, true)?;
            let name = key_text(key);
            if name.is_empty() {
                return refuse(format!("Deployment subsystem key is empty: {shown}"));
            }
            if subsystem.name != name {
                return refuse(format!(
                    "Deployment subsystem key {} does not match manifest subsystem.name {}: {}",
                    repr_text(&name), repr_text(&subsystem.name), subsystem.path.display()));
            }
            subsystems.insert(name, subsystem);
        }
        let mut instances = OrderedMap::new();
        for (key, entry) in section(&document, "instances", &path)? {
            let name = key_text(key);
            if name.is_empty() {
                return refuse(format!("Deployment instance key is empty: {shown}"));
            }
            if subsystems.contains_key(&name) {
                return refuse(format!("Deployment instance duplicates subsystem name: {name}"));
            }
            let instance = self.load_instance(directory, name.clone(), entry)?;
            subsystems.insert(name.clone(), SubsystemManifest { name: name.clone(), ..instance.manifest.clone() });
            instances.insert(name, instance);
        }
        let bindings = parse_bindings(get_true(&document, "bindings"))?;

        let deployment = DeploymentManifest { path, kind, version, robot, application, subsystems, bindings, instances };
        validate_deployment_platform_application(&deployment)?;
        for source in deployment.bindings.keys() {
            deployment.resolve(&source.subsystem, &source.interface, None)?;
        }
        validate_control_binding_group_identity(&deployment, &self.contracts)?;
        for subsystem in deployment.subsystems.values() {
            validate_required_bindings_for_subsystem(subsystem, &deployment)?;
        }
        validate_deployment_spatial_topology(&deployment)?;
        Ok(deployment)
    }

    fn load_instance(&self, directory: &Path, name: String, value: &Tree) -> Result<DeploymentInstance> {
        let Some(entry) = python::as_mapping(value) else {
            return refuse(format!("Deployment instance {name} must be a mapping"));
        };
        let file = |field| Some(text_field(entry, field)).filter(|file| !file.is_empty()).map(|file| resolve(&directory.join(file))).transpose();
        let package = file("package")?;
        let manifest_path = match (file("manifest")?, &package) {
            (Some(path), _) => path,
            (None, Some(package)) => package_subsystem_manifest(package)?,
            (None, None) => return refuse(format!("Deployment instance {name} must define manifest or package")),
        };
        if get(entry, "slot").is_some() {
            return refuse(format!("Deployment instance {name} uses deprecated `slot`; use `slots` mapping"));
        }
        let slots = string_mapping(get(entry, "slots"), &format!("instances.{name}.slots"))?;
        if let Some((slot, _)) = slots.iter().find(|(_, interface)| interface.is_empty()) {
            return refuse(format!("instances.{name}.slots.{slot} must name a provided interface"));
        }
        let mut launch = text_field_or(entry, "launch", "managed");
        if launch.is_empty() {
            launch = "managed".into();
        }
        if !DEPLOYMENT_LAUNCH_MODES.contains(&launch.as_str()) {
            return refuse(format!(
                "Deployment instance {name} has unsupported launch mode {}; expected one of {}",
                repr_text(&launch), DEPLOYMENT_LAUNCH_MODES.join(", ")));
        }
        let host = Some(text_field(entry, "host")).filter(|host| !host.is_empty());
        let params = string_mapping(get(entry, "params"), &format!("instances.{name}.params"))?;
        let manifest = self.load_package_subsystem_manifest(&manifest_path, package.as_deref(), true)?;
        Ok(DeploymentInstance { name, manifest, package, slots, launch, host, params })
    }
}

/// An optional section of a deployment that must be a mapping.
fn section<'a>(document: &'a Mapping, name: &str, path: &Path) -> Result<&'a Mapping> {
    match get_true(document, name) {
        None => Ok(&[]),
        Some(value) => python::as_mapping(value)
            .ok_or_else(|| ManifestError::new(format!("Deployment manifest {name} must be a mapping: {}", path.display()))),
    }
}

fn optional_manifest_ref(value: Option<&Tree>, field_name: &str) -> Result<Option<PathBuf>> {
    let file = match value {
        None => return Ok(None),
        Some(Tree::Mapping(entry)) => text_field(entry, "manifest"),
        Some(value) => match python::as_text(value) {
            Some(file) => python::strip(file).to_string(),
            None => return refuse(format!("{field_name} must be a path string or mapping with manifest")),
        },
    };
    Ok(Some(file).filter(|file| !file.is_empty()).map(PathBuf::from))
}

fn subsystem_manifest_ref(value: &Tree) -> Result<PathBuf> {
    if let Some(file) = python::as_text(value) {
        return Ok(file.into());
    }
    match python::as_mapping(value).map(|entry| text_field(entry, "manifest")).filter(|file| !file.is_empty()) {
        Some(file) => Ok(file.into()),
        None => refuse("Deployment subsystem entry must be a manifest path or mapping with manifest".into()),
    }
}

/// The subsystem manifest that `package.yaml` names.
fn package_subsystem_manifest(package: &Path) -> Result<PathBuf> {
    let document = load_yaml_mapping(&package.join("package.yaml"), "package manifest")?.entries;
    let mut file = text_field_or(&document, "subsystem_manifest", DEFAULT_SUBSYSTEM_MANIFEST);
    if file.is_empty() {
        file = DEFAULT_SUBSYSTEM_MANIFEST.into();
    }
    package_relative_path(package, &file, "subsystem_manifest", false)
}

fn parse_bindings(value: Option<&Tree>) -> Result<OrderedMap<BindingReference, BindingReference>> {
    let mut bindings = OrderedMap::new();
    let Some(value) = value else { return Ok(bindings) };
    let Some(entries) = python::as_mapping(value) else { return refuse("Deployment bindings must be a mapping".into()) };
    for (key, target) in entries {
        let source = BindingReference::parse(&python::text_of_value(&key.meaning), "binding key")?;
        let shown = source.format();
        let target = match target {
            Tree::Mapping(target) if get(target, "select").is_some() =>
                return refuse(format!("Selector bindings are not supported yet: {shown}")),
            Tree::Mapping(target) => get_true(target, "to").map(python::text).unwrap_or_default(),
            other => match python::as_text(other) {
                Some(target) => target.to_string(),
                None => return refuse(format!("Binding value must be a string or mapping: {shown}")),
            },
        };
        let target = BindingReference::parse(&target, &format!("binding {shown}.to"))?;
        bindings.insert(source, target);
    }
    Ok(bindings)
}

pub(super) fn validate_required_bindings_for_subsystem(subsystem: &SubsystemManifest, deployment: &DeploymentManifest) -> Result<Vec<BoundInterface>> {
    subsystem.requires.iter().filter(|(_, requirement)| requirement.required)
        .map(|(name, _)| deployment.resolve(&subsystem.name, name, None)).collect()
}

pub(crate) fn unresolved_interface_warnings(deployment: &DeploymentManifest) -> Vec<String> {
    let mut subsystems = deployment.subsystems.iter().collect::<Vec<_>>();
    subsystems.sort_by_key(|(name, _)| *name);
    let mut warnings = Vec::new();
    for (name, subsystem) in subsystems {
        for (section, interfaces) in [("provides", &subsystem.provides), ("requires", &subsystem.requires)] {
            let mut unresolved = interfaces.iter().filter(|(_, entry)| entry.visibility == UNRESOLVED_VISIBILITY).collect::<Vec<_>>();
            unresolved.sort_by_key(|(interface, _)| *interface);
            warnings.extend(unresolved.into_iter().map(|(interface, entry)| format!(
                "Deployment subsystem {name}: {section}.{interface} uses contract {}, \
                 which this process does not know; nothing is bound to it, so it is ignored", repr_text(&entry.contract))));
        }
        let mut actions = subsystem.unresolved_actions.iter().collect::<Vec<_>>();
        actions.sort_unstable();
        warnings.extend(actions.into_iter().map(|action| format!(
            "Deployment subsystem {name}: this process does not know Action {}, so it is ignored", repr_text(action))));
    }
    warnings
}
