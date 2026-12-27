//! Manifests of subsystems, robots, applications and deployments.
//!
//! The rules, the order in which problems are found and the texts of the errors
//! are those of the Python SDK (`r2kernel.manifest`), so a manifest is accepted
//! or refused alike in every language.
//!
//! A running subsystem has its own manifest already, see
//! [`Context::subsystem_manifest`](crate::Context::subsystem_manifest). The
//! functions here are for tools that read manifests.
mod action;
mod contracts;
mod declarations;
mod deployment;
mod dictionary;
mod digest;
mod endpoints;
mod fields;
mod interface;
mod library;
mod loader;
mod model;
mod ordered;
mod paths;
mod platform;
mod policy;
mod python;
mod resolve;
mod search;
mod spatial;
mod spec_roots;

#[cfg(test)]
mod parity_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use std::path::Path;

pub(crate) use deployment::unresolved_interface_warnings;
pub(crate) use endpoints::RuntimeEndpoints;
pub(crate) use library::RuntimeLibrary;
pub(crate) use loader::ManifestLoader;
pub(crate) use model::ProvidedFramePort;
pub use model::{
    ActionRequirements, ApplicationManifest, BindingReference, BoundInterface, DeploymentInstance, DeploymentManifest,
    ExportDeclaration, InterfaceDeclaration, ManifestError, RobotPlatformManifest, RobotPlatformSlot, SpatialDeclaration,
    SpatialMountDeclaration, SpatialPortDeclaration, SpatialPortReference, SubsystemManifest, UNRESOLVED_VISIBILITY,
};
pub use ordered::OrderedMap;
pub(crate) use spec_roots::caller_package_spec_roots;

/// The result of reading a manifest.
pub type Result<T, E = ManifestError> = std::result::Result<T, E>;

/// Reads and checks the subsystem manifest at `path` with the contracts of its
/// package: `package_root`, else the nearest directory above with a `package.yaml`.
pub fn load_subsystem_manifest(path: impl AsRef<Path>, package_root: Option<&Path>) -> Result<SubsystemManifest> {
    ManifestLoader::new(&RuntimeLibrary)?.load_subsystem_manifest(path.as_ref(), package_root)
}

/// Reads and checks a robot platform manifest.
pub fn load_robot_platform_manifest(path: impl AsRef<Path>) -> Result<RobotPlatformManifest> {
    ManifestLoader::new(&RuntimeLibrary)?.load_robot_platform_manifest(path.as_ref())
}

/// The application view of a subsystem manifest with the role `app`.
pub fn load_application_manifest(path: impl AsRef<Path>) -> Result<ApplicationManifest> {
    ManifestLoader::new(&RuntimeLibrary)?.load_application_manifest(path.as_ref())
}

/// Reads a deployment with every manifest it names, and checks it as a whole.
pub fn load_deployment_manifest(path: impl AsRef<Path>) -> Result<DeploymentManifest> {
    ManifestLoader::new(&RuntimeLibrary)?.load_deployment_manifest(path.as_ref())
}

/// The targets of every required interface of `subsystem`.
pub fn validate_required_bindings_for_subsystem(
    subsystem: &SubsystemManifest,
    deployment: &DeploymentManifest,
) -> Result<Vec<BoundInterface>> {
    deployment::validate_required_bindings_for_subsystem(subsystem, deployment)
}
