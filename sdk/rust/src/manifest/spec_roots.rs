//! The directories that contracts are searched in.
use std::path::{Path, PathBuf};

use super::paths::{current_directory, expand_user, resolve};
use super::Result;

/// A complete dictionary that replaces the installed one.
const SPEC_ROOT_ENV: &str = "R2KERNEL_SPEC_ROOT";
/// More dictionary directories.
const SPEC_PATH_ENV: &str = "R2KERNEL_SPEC_PATH";
/// The contract directories of the package a launcher starts.
const CONTRACT_SPEC_ROOTS_ENV: &str = "R2KERNEL_CONTRACT_SPEC_ROOTS";
const PREFIX_ENV: &str = "R2KERNEL_PREFIX";
/// The trees every dictionary has. `actions` came later.
const BASE_TREES: [&str; 3] = ["messages", "apis", "components"];

/// The roots for a manifest whose package declares none.
pub(super) fn ambient_spec_roots() -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    let listed = [CONTRACT_SPEC_ROOTS_ENV, SPEC_PATH_ENV].into_iter().flat_map(environment_paths);
    for root in listed.chain(environment_path(SPEC_ROOT_ENV)) {
        push_existing(&mut roots, expand_user(&root)?);
    }
    let directory = current_directory()?;
    push_existing(&mut roots, directory.join("r2kernel-spec"));
    push_existing(&mut roots, directory.join("spec"));
    installed_spec_roots().into_iter().for_each(|root| push_existing(&mut roots, root));
    Ok(roots)
}

/// The roots for the manifest of a package with roots of its own.
///
/// A launcher puts the roots of the package it starts in front of
/// `R2KERNEL_SPEC_PATH`. They are private to that package and left out here.
pub(super) fn package_scope(package_roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    package_roots.iter().for_each(|root| push_existing(&mut roots, root.clone()));
    let resolved = |roots: Vec<PathBuf>| roots.iter().map(|root| resolve(&expand_user(root)?)).collect::<Result<Vec<_>>>();
    let caller = resolved(environment_paths(CONTRACT_SPEC_ROOTS_ENV))?;
    let mut dictionaries = resolved(environment_paths(SPEC_PATH_ENV))?;
    dictionaries.retain(|root| !caller.contains(root));
    dictionaries.extend(resolved(Vec::from_iter(environment_path(SPEC_ROOT_ENV)))?);
    dictionaries.into_iter().for_each(|root| push_existing(&mut roots, root));
    for root in installed_spec_roots() {
        push_existing(&mut roots, resolve(&root)?);
    }
    Ok(roots)
}

/// The directory with the complete standard dictionary, if one is installed.
pub(super) fn installed_dictionary_root() -> Result<Option<PathBuf>> {
    let mut candidates = Vec::new();
    if let Some(root) = environment_path(SPEC_ROOT_ENV) {
        candidates.push(expand_user(&root)?);
    }
    if let Some(prefix) = environment_path(PREFIX_ENV) {
        candidates.push(expand_user(&prefix)?.join("spec"));
    }
    candidates.extend(installed_spec_roots());
    candidates.iter().find(|root| is_dictionary_root(root)).map(|root| resolve(root)).transpose()
}

/// The contract directories of its own package that a launcher gave this process.
pub fn caller_package_spec_roots() -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for root in environment_paths(CONTRACT_SPEC_ROOTS_ENV) {
        let root = expand_user(&root)?;
        if root.is_dir() {
            push_existing(&mut roots, resolve(&root)?);
        }
    }
    Ok(roots)
}

fn is_dictionary_root(root: &Path) -> bool {
    root.join("defaults.yaml").is_file() && BASE_TREES.iter().all(|tree| root.join(tree).is_dir())
}

fn installed_spec_roots() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from("/opt/r2kernel/spec"), PathBuf::from("/opt/r2kernel/runtime/spec")];
    if let Some(directory) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        candidates.push(directory.join("spec"));
        if let Some(bundle) = directory.parent() {
            candidates.push(bundle.join("spec"));
            candidates.push(bundle.join("runtime/spec"));
        }
    }
    let mut roots = Vec::new();
    candidates.into_iter().for_each(|root| push_existing(&mut roots, root));
    roots
}

fn environment_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|path| !path.is_empty()).map(PathBuf::from)
}

/// The paths of a variable that lists several, separated by `:`.
fn environment_paths(name: &str) -> Vec<PathBuf> {
    let value = std::env::var_os(name).unwrap_or_default();
    std::env::split_paths(&value).filter(|path| !path.as_os_str().is_empty()).collect()
}

fn push_existing(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if root.exists() && !roots.contains(&root) {
        roots.push(root);
    }
}
