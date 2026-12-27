//! File paths, resolved as Python's `pathlib` resolves them.
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::model::ManifestError;
use super::python::{repr_text, strip};
use super::Result;

/// The number of symbolic links Linux follows in one path.
const MAX_LINKS: usize = 40;

/// `Path.resolve()`: absolute and without symbolic links. The path, or its last
/// parts, need not exist.
pub(super) fn resolve(path: &Path) -> Result<PathBuf> {
    let mut resolved = if path.is_absolute() { PathBuf::from("/") } else { current_directory()? };
    let mut pending = parts(path);
    let mut links = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        resolved.push(part);
        // Fails for everything that is not a symbolic link.
        let Ok(target) = std::fs::read_link(&resolved) else { continue };
        links += 1;
        if links > MAX_LINKS {
            return Err(ManifestError::new(format!("Symlink loop from {}", repr_path(&resolved))));
        }
        if target.is_absolute() {
            resolved = PathBuf::from("/");
        } else {
            resolved.pop();
        }
        pending.extend(parts(&target));
    }
    Ok(resolved)
}

/// The names of a path, last first.
fn parts(path: &Path) -> Vec<OsString> {
    path.components().rev().filter_map(|part| match part {
        Component::Normal(name) => Some(name.to_os_string()),
        Component::ParentDir => Some("..".into()),
        _ => None,
    }).collect()
}

pub(super) fn current_directory() -> Result<PathBuf> {
    std::env::current_dir().map_err(|error| ManifestError::new(format!("the working directory cannot be read: {error}")))
}

/// `Path.expanduser()`: a leading `~` or `~user` is a home directory.
// Deprecated until Rust 1.87 for its behavior on Windows.
#[allow(deprecated)]
pub(super) fn expand_user(path: &Path) -> Result<PathBuf> {
    let mut parts = path.components();
    let Some(user) = parts.next().and_then(|first| first.as_os_str().to_str()?.strip_prefix('~')) else { return Ok(path.into()) };
    let home = if user.is_empty() { std::env::home_dir() } else { home_of(user) };
    let home = home.ok_or_else(|| ManifestError::new("Could not determine home directory."))?;
    Ok(home.join(parts.as_path()))
}

fn home_of(user: &str) -> Option<PathBuf> {
    let accounts = std::fs::read_to_string("/etc/passwd").ok()?;
    accounts.lines().map(|line| line.split(':').collect::<Vec<_>>())
        .find(|account| account.first() == Some(&user))?.get(5).map(PathBuf::from)
}

/// `Path.parent`: the root is its own parent.
pub(super) fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// Whether a path from a manifest could leave the directory it is relative to.
pub(super) fn leaves_directory(relative: &Path) -> bool {
    relative.is_absolute() || relative.components().any(|part| part == Component::ParentDir)
}

/// A file or directory that a package names by its path inside the package.
pub(super) fn package_relative_path(package_root: &Path, raw: &str, field_name: &str, directory: bool) -> Result<PathBuf> {
    let refuse = |rule: &str| Err(ManifestError::new(format!("{field_name} must {rule}: {}", repr_text(raw))));
    let relative = Path::new(raw);
    if strip(raw).is_empty() || leaves_directory(relative) {
        return refuse("be a nonempty package-relative path without '..'");
    }
    let resolved = resolve(&package_root.join(relative))?;
    if !resolved.starts_with(resolve(package_root)?) {
        return refuse("remain inside package directory");
    }
    match directory {
        true if !resolved.is_dir() => refuse("name an existing directory"),
        false if !resolved.is_file() => refuse("name an existing file"),
        _ => Ok(resolved),
    }
}

pub(super) fn repr_path(path: &Path) -> String {
    repr_text(&path.to_string_lossy())
}

/// The text of the system for an error, such as `Permission denied`.
pub(super) fn reason(error: &io::Error) -> String {
    let text = error.to_string();
    match text.split_once(" (os error ") {
        Some((reason, _)) => reason.to_string(),
        None => text,
    }
}

/// `str()` of the `OSError` that a failed access to `path` raises.
pub(super) fn os_error(error: &io::Error, path: &Path) -> String {
    match error.raw_os_error() {
        Some(code) => format!("[Errno {code}] {}: {}", reason(error), repr_path(path)),
        None => format!("{}: {}", repr_path(path), reason(error)),
    }
}
