//! What the manifest files declare.
use std::fmt;
use std::path::PathBuf;

use serde_json::{Map, Value};

use super::ordered::OrderedMap;
use super::python::{self, repr_text};
use super::Result;

pub(super) const SUBSYSTEM_ROLES: [&str; 4] = ["app", "component", "gateway", "compound"];
pub(super) const ROBOT_PLATFORM_ROLES: [&str; 3] = ["component", "gateway", "compound"];
pub(super) const DEPLOYMENT_LAUNCH_MODES: [&str; 3] = ["managed", "external", "federated"];
pub(super) const INTERFACE_VISIBILITIES: [&str; 2] = ["public", "internal"];
pub(super) const SPATIAL_PARTICIPATION: [&str; 2] = ["none", "required"];
pub(super) const SPATIAL_PORT_DIRECTIONS: [&str; 2] = ["import", "export"];
/// The visibility the deployment loader gives an interface whose public
/// contract this process does not know. It is never written in a manifest, and
/// nothing can be bound to such an interface.
pub const UNRESOLVED_VISIBILITY: &str = "unresolved";

/// A manifest, or a file it needs, is invalid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    message: String,
}

impl ManifestError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }

    /// The reason.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ManifestError {}

/// One entry of `provides` or `requires`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct InterfaceDeclaration {
    /// The key of the entry.
    pub name: String,
    /// The contract, such as `api.locomotion.odometry.v2`.
    pub contract: String,
    /// `public`, `internal` or [`UNRESOLVED_VISIBILITY`].
    pub visibility: String,
    /// Whether the subsystem needs a binding for it.
    pub required: bool,
    /// How many providers it takes; always `one`.
    pub cardinality: String,
    /// Free labels of the author.
    pub labels: OrderedMap<String, String>,
    /// Endpoint kind to endpoint names; only internal interfaces declare them.
    pub endpoints: OrderedMap<String, Vec<String>>,
    /// The Actions of an `api.platform.v1` requirement.
    pub actions: Option<ActionRequirements>,
}

/// The Actions a platform must or may offer to an App.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ActionRequirements {
    /// Without these the App cannot work.
    pub required: Vec<String>,
    /// The App uses these when the platform offers them.
    pub optional: Vec<String>,
}

/// An API that a compound offers through one of its requirements.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExportDeclaration {
    /// The key of the entry, which Apps bind to.
    pub name: String,
    /// The `api.*` contract that it offers.
    pub contract: String,
    /// The requirement that serves it.
    pub requirement: String,
}

/// A spatial port of the subsystem bound to `requirement`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpatialPortReference {
    /// A key of `requires`.
    pub requirement: String,
    /// A key of `spatial.ports` of the bound subsystem.
    pub port: String,
}

/// A port has either a `frame` or a `source`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpatialPortDeclaration {
    /// The key of the entry.
    pub name: String,
    /// `import` or `export`.
    pub direction: String,
    /// What the frame stands for, such as `mounting_frame`.
    pub semantic: String,
    /// The local frame of the subsystem.
    pub frame: Option<String>,
    /// Whether the port must be connected.
    pub required: bool,
    /// The port of a bound subsystem that this one passes on.
    pub source: Option<SpatialPortReference>,
}

/// A fixed connection between ports of two bound subsystems.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SpatialMountDeclaration {
    /// The key of the entry.
    pub name: String,
    /// The port that `translation` is measured from.
    pub parent: SpatialPortReference,
    /// The port that is placed.
    pub child: SpatialPortReference,
    /// In metres.
    pub translation: [f64; 3],
    /// A unit quaternion in the order x, y, z, w.
    pub rotation_xyzw: [f64; 4],
}

/// The `spatial` section of a subsystem.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SpatialDeclaration {
    /// `none` or `required`.
    pub participation: String,
    /// Frames that other subsystems can connect to.
    pub ports: OrderedMap<String, SpatialPortDeclaration>,
    /// Connections that a Compound makes between its parts.
    pub mounts: Vec<SpatialMountDeclaration>,
}

impl Default for SpatialDeclaration {
    fn default() -> Self {
        Self { participation: "none".into(), ports: OrderedMap::new(), mounts: Vec::new() }
    }
}

/// `<subsystem>.<interface>`. The name of the subsystem may contain dots.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub struct BindingReference {
    /// The name of the subsystem.
    pub subsystem: String,
    /// The key of its provided or required interface.
    pub interface: String,
}

impl BindingReference {
    /// The interface `interface` of the subsystem `subsystem`.
    pub fn new(subsystem: impl Into<String>, interface: impl Into<String>) -> Self {
        Self { subsystem: subsystem.into(), interface: interface.into() }
    }

    /// Splits `value` at its last dot. Errors name `field_name`.
    pub fn parse(value: &str, field_name: &str) -> Result<Self> {
        match python::strip(value).rsplit_once('.').map(|(subsystem, interface)| (python::strip(subsystem), python::strip(interface))) {
            Some((subsystem, interface)) if !subsystem.is_empty() && !interface.is_empty() => Ok(Self::new(subsystem, interface)),
            _ => Err(ManifestError::new(format!("{field_name} must use '<subsystem>.<interface>': {}", repr_text(value)))),
        }
    }

    /// The text `<subsystem>.<interface>`.
    pub fn format(&self) -> String {
        format!("{}.{}", self.subsystem, self.interface)
    }
}

/// A requirement and the provided interface that serves it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BoundInterface {
    /// The key of the requirement.
    pub requirement: String,
    /// The subsystem that serves it.
    pub target_subsystem: String,
    /// The provided interface that serves it.
    pub provider_interface: String,
    /// The contract that both sides declare.
    pub contract: String,
}

/// A `subsystem.yaml` file.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct SubsystemManifest {
    /// The file.
    pub path: PathBuf,
    /// Always `r2kernel.subsystem`.
    pub kind: String,
    /// The version of the file format.
    pub version: i64,
    /// The name of the subsystem, such as `gateway.imu`.
    pub name: String,
    /// `app`, `component`, `gateway` or `compound`.
    pub role: String,
    /// What the subsystem offers, by interface name.
    pub provides: OrderedMap<String, InterfaceDeclaration>,
    /// What the subsystem needs, by interface name.
    pub requires: OrderedMap<String, InterfaceDeclaration>,
    /// What a Compound offers to Apps, by interface name.
    pub exports: OrderedMap<String, ExportDeclaration>,
    /// The frames of the subsystem.
    pub spatial: SpatialDeclaration,
    /// The Actions a platform executor offers, with their provider and resources.
    pub(crate) platform_catalog: OrderedMap<String, Map<String, Value>>,
    pub(crate) action_hashes: OrderedMap<String, String>,
    pub(crate) action_layout_hashes: OrderedMap<String, String>,
    /// Actions of another subsystem of the deployment that this process does not know.
    pub(crate) unresolved_actions: Vec<String>,
}

impl SubsystemManifest {
    /// The Actions that every `api.platform.v1` requirement names.
    pub fn action_requirements(&self) -> OrderedMap<String, ActionRequirements> {
        self.requires.iter().filter_map(|(name, entry)| Some((name.clone(), entry.actions.clone()?))).collect()
    }

    /// The `component.*` contracts of the public provided interfaces.
    pub fn declared_components(&self) -> Vec<String> {
        self.declared_contracts("component.")
    }

    /// The `api.*` contracts of the public provided interfaces.
    pub fn declared_apis(&self) -> Vec<String> {
        self.declared_contracts("api.")
    }

    fn declared_contracts(&self, prefix: &str) -> Vec<String> {
        unique(self.provides.values().filter(|entry| entry.visibility == "public" && entry.contract.starts_with(prefix)).map(|entry| entry.contract.clone()))
    }
}

/// One entry of `instances`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DeploymentInstance {
    /// The name in the deployment.
    pub name: String,
    /// The manifest as written. `DeploymentManifest::subsystems` holds it under
    /// the name of the instance.
    pub manifest: SubsystemManifest,
    /// The folder of the package, when it has one.
    pub package: Option<PathBuf>,
    /// Robot slot to the provided interface that fills it.
    pub slots: OrderedMap<String, String>,
    /// `managed`, `external` or `federated`.
    pub launch: String,
    /// The host that runs it; `None` for the host of the deployment.
    pub host: Option<String>,
    /// Parameters for the program.
    pub params: OrderedMap<String, String>,
}

/// A place in the robot that one subsystem fills.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RobotPlatformSlot {
    /// The key of the entry.
    pub name: String,
    /// `component`, `gateway` or `compound`.
    pub role: String,
    /// The contract that the subsystem must provide.
    pub contract: Option<String>,
    /// A key of `parts`.
    pub part: Option<String>,
    /// Whether a deployment must fill it.
    pub required: bool,
    /// The other keys of the slot.
    pub metadata: Map<String, Value>,
}

/// A `r2kernel.robot.yaml` file.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RobotPlatformManifest {
    /// The file.
    pub path: PathBuf,
    /// Always `r2kernel.robot`.
    pub kind: String,
    /// The version of the file format.
    pub version: i64,
    /// The name of the robot.
    pub name: String,
    /// Labels that an App can ask for.
    pub platforms: Vec<String>,
    /// The `kinematics` section as written.
    pub kinematics: Map<String, Value>,
    /// The physical parts of the robot, as written.
    pub parts: OrderedMap<String, Map<String, Value>>,
    /// The places that subsystems fill.
    pub slots: OrderedMap<String, RobotPlatformSlot>,
}

/// The manifest of a subsystem with the role `app`, as an application.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ApplicationManifest {
    /// The file.
    pub path: PathBuf,
    /// Always `r2kernel.subsystem`.
    pub kind: String,
    /// The version of the file format.
    pub version: i64,
    /// The name of the App.
    pub name: String,
    /// The subsystem manifest of the App.
    pub subsystem_manifest: Option<PathBuf>,
    /// Labels of the robots the App supports.
    pub platforms: Vec<String>,
    /// Labels of the robots the App requires.
    pub required_robot_platforms: Vec<String>,
    /// The `frontend` section as written.
    pub frontend: Map<String, Value>,
}

/// A `r2kernel.deployment.yaml` file with the files it names.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DeploymentManifest {
    /// The file.
    pub path: PathBuf,
    /// Always `r2kernel.deployment`.
    pub kind: String,
    /// The version of the file format.
    pub version: i64,
    /// The robot, when the deployment names one.
    pub robot: Option<RobotPlatformManifest>,
    /// The App, when the deployment names one.
    pub application: Option<ApplicationManifest>,
    /// Every subsystem and instance by its name in the deployment.
    pub subsystems: OrderedMap<String, SubsystemManifest>,
    /// Requirement to the provided interface that serves it.
    pub bindings: OrderedMap<BindingReference, BindingReference>,
    /// The entries of `instances`, by name.
    pub instances: OrderedMap<String, DeploymentInstance>,
}

/// A difference between a manifest and the endpoints registered at runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeManifestIssue {
    pub interface: String,
    pub endpoint_kind: String,
    pub endpoint: String,
    pub message: String,
}

/// A field of a published sample that must carry the frame of a spatial port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvidedFramePort {
    pub field: String,
    pub port: String,
    pub frame: String,
    pub contract: String,
}

pub(super) fn unknown_public_contract(field_name: &str, contract: &str) -> ManifestError {
    ManifestError::new(format!(
        "{field_name} uses unknown public contract {}; public subsystem interfaces must reference a R2Kernel spec contract \
         (component.* or api.*). Use visibility: internal for private/tutorial wiring.", repr_text(contract)))
}

pub(super) fn reject_unresolved(declaration: &InterfaceDeclaration, field_name: &str) -> Result<()> {
    if declaration.visibility == UNRESOLVED_VISIBILITY {
        return Err(unknown_public_contract(field_name, &declaration.contract));
    }
    Ok(())
}

/// The values in the order of their first appearance.
pub(super) fn unique<T: PartialEq>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut result = Vec::new();
    for value in values {
        if !result.contains(&value) {
            result.push(value);
        }
    }
    result
}
