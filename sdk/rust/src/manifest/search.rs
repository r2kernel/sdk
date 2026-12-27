//! Where a subsystem finds its manifest and its deployment.
use std::path::{Path, PathBuf};

use super::deployment::validate_required_bindings_for_subsystem;
use super::loader::ManifestLoader;
use super::model::{DeploymentManifest, ManifestError, SubsystemManifest};
use super::paths::{current_directory, expand_user, parent, resolve};
use super::python::repr_text;
use super::Result;

const SUBSYSTEM_MANIFEST_ENV: &str = "R2KERNEL_SUBSYSTEM_MANIFEST";
const DEPLOYMENT_MANIFEST_ENV: &str = "R2KERNEL_DEPLOYMENT_MANIFEST";
const SUBSYSTEM_MANIFEST_FILE: &str = "subsystem.yaml";
const DEPLOYMENT_MANIFEST_FILE: &str = "r2kernel.deployment.yaml";

/// The manifest of the subsystem `name`, or `None`. The first that exists of:
/// `manifest_path`, or without it `R2KERNEL_SUBSYSTEM_MANIFEST`; then
/// `<name>.subsystem.yaml` and `subsystem.yaml`, first two directories above
/// `user_data_path` and then in the working directory.
pub fn resolve_subsystem_manifest_path(name: &str, user_data_path: &Path, manifest_path: Option<&Path>) -> Result<Option<PathBuf>> {
    let mut candidates = explicit_path(manifest_path, SUBSYSTEM_MANIFEST_ENV)?;
    let user_data = resolve(user_data_path)?;
    for directory in [parent(parent(&user_data)), &current_directory()?] {
        candidates.push(directory.join(format!("{name}.{SUBSYSTEM_MANIFEST_FILE}")));
        candidates.push(directory.join(SUBSYSTEM_MANIFEST_FILE));
    }
    first_existing(&candidates)
}

/// The deployment of the subsystem with the manifest at `subsystem_manifest`,
/// or `None`. The first that exists of: `deployment_manifest_path`, or without
/// it `R2KERNEL_DEPLOYMENT_MANIFEST`; then `r2kernel.deployment.yaml` next to
/// the manifest, in the directory above and in the working directory.
pub fn resolve_deployment_manifest_path(subsystem_manifest: &Path, deployment_manifest_path: Option<&Path>) -> Result<Option<PathBuf>> {
    let mut candidates = explicit_path(deployment_manifest_path, DEPLOYMENT_MANIFEST_ENV)?;
    let directory = parent(subsystem_manifest);
    for directory in [directory, parent(directory), &current_directory()?] {
        candidates.push(directory.join(DEPLOYMENT_MANIFEST_FILE));
    }
    first_existing(&candidates)
}

fn explicit_path(option: Option<&Path>, variable: &str) -> Result<Vec<PathBuf>> {
    let given = |path: &PathBuf| !path.as_os_str().is_empty();
    let path = option.map(PathBuf::from).filter(given).or_else(|| std::env::var_os(variable).map(PathBuf::from).filter(given));
    path.iter().map(|path| expand_user(path)).collect()
}

fn first_existing(candidates: &[PathBuf]) -> Result<Option<PathBuf>> {
    for candidate in candidates {
        let path = resolve(candidate)?;
        if path.exists() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

impl ManifestLoader<'_> {
    pub fn load_required_subsystem_manifest(&self, name: &str, user_data_path: &Path, manifest_path: Option<&Path>) -> Result<SubsystemManifest> {
        let Some(path) = resolve_subsystem_manifest_path(name, user_data_path, manifest_path)? else {
            return Err(ManifestError::new(format!(
                "Subsystem manifest is required for {name}. Pass manifest_path, set {SUBSYSTEM_MANIFEST_ENV}, or place \
                 {name}.{SUBSYSTEM_MANIFEST_FILE} or {SUBSYSTEM_MANIFEST_FILE} in the working directory or two directories \
                 above the user data path.")));
        };
        let manifest = self.load_subsystem_manifest(&path, None)?;
        if manifest.name != name {
            return Err(ManifestError::new(format!(
                "Subsystem name {} does not match manifest subsystem.name {}: {}",
                repr_text(name), repr_text(&manifest.name), manifest.path.display())));
        }
        Ok(manifest)
    }

    pub fn load_deployment_manifest_if_needed(
        &self,
        subsystem: &SubsystemManifest,
        deployment_manifest_path: Option<&Path>,
    ) -> Result<Option<DeploymentManifest>> {
        let Some(path) = resolve_deployment_manifest_path(&subsystem.path, deployment_manifest_path)? else { return Ok(None) };
        let deployment = self.load_deployment_manifest(&path)?;
        validate_required_bindings_for_subsystem(subsystem, &deployment)?;
        Ok(Some(deployment))
    }
}
