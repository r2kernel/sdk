//! Reading subsystem, robot and application manifests.
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::action::{action_messages, attach_action_contracts, reject_repeated_action_keys};
use super::contracts::Contracts;
use super::declarations::{parse_export_declarations, parse_interface_declarations};
use super::dictionary::StandardDictionary;
use super::fields::{free_mapping, load_yaml_mapping, nested_mapping, string_tuple};
use super::library::SpecLibrary;
use super::model::{
    ApplicationManifest, ManifestError, ProvidedFramePort, RobotPlatformManifest, SubsystemManifest, SUBSYSTEM_ROLES,
};
use super::ordered::OrderedMap;
use super::paths::{expand_user, package_relative_path, resolve};
use super::platform::parse_robot_platform_slots;
use super::policy::validate_role_endpoint_policy;
use super::python::{self, get, get_true, present, repr_text, text_field};
use super::spatial::{parse_spatial_declaration, provided_frame_ports, validate_subsystem_spatial_conformance};
use super::spec_roots::{ambient_spec_roots, package_scope};
use super::Result;
use crate::yaml::Tree;

const SUBSYSTEM_KIND: &str = "r2kernel.subsystem";
const ROBOT_KIND: &str = "r2kernel.robot";

/// Reads manifests with one runtime library.
///
/// A loader reads the environment, the working directory and each contract
/// once. Use a new one to see a change.
pub struct ManifestLoader<'a> {
    library: &'a dyn SpecLibrary,
    /// The contracts for everything outside a package with its own.
    pub(super) contracts: Contracts<'a>,
    dictionary: OnceCell<StandardDictionary>,
}

impl<'a> ManifestLoader<'a> {
    pub fn new(library: &'a dyn SpecLibrary) -> Result<Self> {
        Ok(Self { library, contracts: Contracts::new(library, ambient_spec_roots()?), dictionary: OnceCell::new() })
    }

    pub fn load_subsystem_manifest(&self, path: &Path, package_root: Option<&Path>) -> Result<SubsystemManifest> {
        self.load_package_subsystem_manifest(path, package_root, false)
    }

    /// See [`parse_interface_declarations`] for `deployed`.
    pub(super) fn load_package_subsystem_manifest(&self, path: &Path, package_root: Option<&Path>, deployed: bool) -> Result<SubsystemManifest> {
        let path = resolve(&expand_user(path)?)?;
        let roots = subsystem_package_spec_roots(&path, package_root)?;
        self.validate_package_spec_roots(&roots)?;
        self.with_package_contracts(&roots, |contracts| load_subsystem(path, deployed, contracts))
    }

    /// The messages of the Actions that `subsystem` offers or requires. An error
    /// if one of them changed since the manifest was read.
    pub fn action_messages(&self, subsystem: &SubsystemManifest) -> Result<BTreeSet<String>> {
        action_messages(subsystem, &self.contracts)
    }

    pub fn load_robot_platform_manifest(&self, path: &Path) -> Result<RobotPlatformManifest> {
        let path = resolve(&expand_user(path)?)?;
        let document = load_yaml_mapping(&path, "robot manifest")?.entries;
        let shown = path.display();
        let kind = text_field(&document, "kind");
        if kind != ROBOT_KIND {
            return Err(ManifestError::new(format!("Robot manifest kind must be '{ROBOT_KIND}': {shown}")));
        }
        let version = python::version(&document)?;
        let Some(robot) = get(&document, "robot").and_then(python::as_mapping) else {
            return Err(ManifestError::new(format!("Robot manifest must define robot mapping: {shown}")));
        };
        let name = text_field(robot, "name");
        if name.is_empty() {
            return Err(ManifestError::new(format!("Robot manifest is missing robot.name: {shown}")));
        }
        if get(&document, "capabilities").or_else(|| get(robot, "capabilities")).is_some() {
            return Err(ManifestError::new(format!(
                "robot manifest field `capabilities` is not supported; declare api.* requirements \
                 on subsystems and bind them in the deployment: {shown}")));
        }
        let slots = parse_robot_platform_slots(get(&document, "slots"), &path, &self.contracts)?;
        let platforms = [robot, &document].into_iter().find_map(|mapping| get_true(mapping, "profiles").or_else(|| get_true(mapping, "platforms")));
        Ok(RobotPlatformManifest {
            platforms: string_tuple(platforms)?,
            kinematics: free_mapping(get(&document, "kinematics"), "kinematics")?,
            parts: nested_mapping(get(&document, "parts"), "parts")?,
            path, kind, version, name, slots,
        })
    }

    pub fn load_application_manifest(&self, path: &Path) -> Result<ApplicationManifest> {
        self.load_application(path, false)
    }

    pub(super) fn load_application(&self, path: &Path, deployed: bool) -> Result<ApplicationManifest> {
        let path = resolve(&expand_user(path)?)?;
        let document = load_yaml_mapping(&path, "application manifest")?.entries;
        let shown = path.display();
        let kind = text_field(&document, "kind");
        let version = python::version(&document)?;
        if kind != SUBSYSTEM_KIND {
            return Err(ManifestError::new(format!("Application manifest kind must be an app-role '{SUBSYSTEM_KIND}': {shown}")));
        }
        let subsystem = self.load_package_subsystem_manifest(&path, None, deployed)?;
        if subsystem.role != "app" {
            return Err(ManifestError::new(format!(
                "Application subsystem manifest {shown} has role {}; expected 'app'", repr_text(&subsystem.role))));
        }
        let section = |value: Option<&'_ Tree>, name: &str| match value {
            None => Ok(Vec::new()),
            Some(Tree::Mapping(entries)) => Ok(entries.clone()),
            Some(_) => Err(ManifestError::new(format!("Application subsystem {name} must be a mapping: {shown}"))),
        };
        let application = section(get_true(&document, "application"), "application section")?;
        let requires_robot = section(get_true(&application, "requires_robot"), "application.requires_robot")?;
        if get(&requires_robot, "capabilities").is_some() {
            return Err(ManifestError::new(format!(
                "application robot requirement field `capabilities` is not supported; declare api.* \
                 requirements and bind them in the deployment: {shown}")));
        }
        let platforms = |section| string_tuple(get_true(section, "profiles").or_else(|| get_true(section, "platforms")));
        Ok(ApplicationManifest {
            platforms: platforms(&application)?,
            required_robot_platforms: platforms(&requires_robot)?,
            frontend: free_mapping(get(&application, "frontend"), "application.frontend")?,
            subsystem_manifest: Some(path.clone()),
            name: subsystem.name,
            path, kind, version,
        })
    }

    pub fn provided_frame_ports(
        &self,
        subsystem: &SubsystemManifest,
        package_root: Option<&Path>,
    ) -> Result<OrderedMap<String, Vec<ProvidedFramePort>>> {
        let roots = subsystem_package_spec_roots(&subsystem.path, package_root)?;
        self.with_package_contracts(&roots, |contracts| provided_frame_ports(subsystem, contracts))
    }

    pub fn validate_package_spec_roots(&self, roots: &[PathBuf]) -> Result<()> {
        if roots.is_empty() {
            return Ok(());
        }
        let dictionary = match self.dictionary.get() {
            Some(dictionary) => dictionary,
            None => {
                let installed = StandardDictionary::installed()?;
                self.dictionary.get_or_init(|| installed)
            }
        };
        dictionary.validate(roots, self.library)
    }

    /// A package without spec roots of its own sees the contracts of the environment.
    fn with_package_contracts<T>(&self, roots: &[PathBuf], read: impl FnOnce(&Contracts) -> Result<T>) -> Result<T> {
        if roots.is_empty() {
            return read(&self.contracts);
        }
        read(&Contracts::new(self.library, package_scope(roots)?))
    }
}

/// The spec roots of the package that holds the manifest at `path`.
fn subsystem_package_spec_roots(path: &Path, package_root: Option<&Path>) -> Result<Vec<PathBuf>> {
    let nearest = || path.ancestors().skip(1).find(|directory| directory.join("package.yaml").is_file());
    let Some(package_root) = package_root.or_else(nearest) else { return Ok(Vec::new()) };
    let package_root = resolve(package_root)?;
    if !path.starts_with(&package_root) {
        return Err(ManifestError::new(format!("Subsystem manifest must remain inside package directory: {}", path.display())));
    }
    let package = load_yaml_mapping(&package_root.join("package.yaml"), "package manifest")?.entries;
    let Some(contracts) = get(&package, "contracts") else { return Ok(Vec::new()) };
    let Some(contracts) = python::as_mapping(contracts) else {
        return Err(ManifestError::new("Package contracts must be a mapping"));
    };
    let names = match get(contracts, "spec_roots") {
        None => Some(Vec::new()),
        Some(Tree::Sequence(roots)) => roots.iter().map(python::as_text).collect(),
        Some(_) => None,
    }.ok_or_else(|| ManifestError::new("Package contracts.spec_roots must be a list of strings"))?;
    let mut roots = Vec::new();
    for name in names {
        let root = package_relative_path(&package_root, name, "contracts.spec_roots", true)?;
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn load_subsystem(path: PathBuf, deployed: bool, contracts: &Contracts) -> Result<SubsystemManifest> {
    let document = load_yaml_mapping(&path, "subsystem manifest")?;
    reject_repeated_action_keys(&document)?;
    let entries = &document.entries;
    let shown = path.display();
    let kind = text_field(entries, "kind");
    if kind != SUBSYSTEM_KIND {
        return Err(ManifestError::new(format!("Subsystem manifest kind must be '{SUBSYSTEM_KIND}': {shown}")));
    }
    let version = python::version(entries)?;
    let Some(subsystem) = get(entries, "subsystem").and_then(python::as_mapping) else {
        return Err(ManifestError::new(format!("Subsystem manifest must define subsystem mapping: {shown}")));
    };
    let name = text_field(subsystem, "name");
    if name.is_empty() {
        return Err(ManifestError::new(format!("Subsystem manifest is missing subsystem.name: {shown}")));
    }
    let role = text_field(subsystem, "role");
    if role.is_empty() {
        return Err(ManifestError::new(format!("Subsystem manifest is missing subsystem.role: {shown}")));
    }
    if !SUBSYSTEM_ROLES.contains(&role.as_str()) {
        return Err(ManifestError::new(format!(
            "Subsystem {name} has unsupported role {}; expected one of {}", repr_text(&role), SUBSYSTEM_ROLES.join(", "))));
    }
    let requires = parse_interface_declarations(present(entries, "requires"), "requires", deployed, contracts)?;
    let provides = parse_interface_declarations(present(entries, "provides"), "provides", deployed, contracts)?;
    let exports = parse_export_declarations(present(entries, "exports"), &role, &requires, &path, contracts)?;
    let mut overlap = provides.keys().filter(|name| exports.contains_key(*name)).map(String::as_str).collect::<Vec<_>>();
    if !overlap.is_empty() {
        overlap.sort_unstable();
        return Err(ManifestError::new(format!(
            "Subsystem {name} declares the same interface in provides and exports: {}", overlap.join(", "))));
    }
    let spatial = parse_spatial_declaration(present(entries, "spatial"), &path)?;
    let manifest = SubsystemManifest {
        path, kind, version, name, role, provides, requires, exports, spatial,
        platform_catalog: OrderedMap::new(),
        action_hashes: OrderedMap::new(),
        action_layout_hashes: OrderedMap::new(),
        unresolved_actions: Vec::new(),
    };
    validate_role_endpoint_policy(&manifest, contracts)?;
    validate_subsystem_spatial_conformance(&manifest, contracts)?;
    provided_frame_ports(&manifest, contracts)?;
    attach_action_contracts(manifest, &document, deployed, contracts)
}
