//! The IDs that package spec roots may define.
//!
//! The roots of a package are searched before the standard dictionary, and IDs
//! without a vendor segment are reserved for that dictionary. A package may
//! therefore hold a standard document only as an identical copy, and may not
//! add an ID under a standard prefix: the kind and first segment of any
//! standard ID, such as `api.locomotion`.
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use super::contracts::relative_spec_path;
use super::library::SpecLibrary;
use super::model::ManifestError;
use super::paths::{reason, repr_path};
use super::python;
use super::spec_roots::installed_dictionary_root;
use super::Result;
use crate::yaml;

const SPEC_DOCUMENT_TREES: [&str; 4] = ["messages", "apis", "components", "actions"];
/// The trees whose documents the runtime library reads by their path.
const IDENTIFIED_TREES: [&str; 3] = ["messages", "apis", "actions"];
const MAX_SPEC_TREE_DEPTH: usize = 16;

/// The standard dictionary that packages are compared with.
pub(super) struct StandardDictionary {
    /// Without an installed dictionary the documents in the runtime library
    /// are compared. That library cannot list its prefixes, so the prefix rule
    /// is then left to the package tools.
    root: Option<PathBuf>,
    prefixes: BTreeSet<String>,
}

impl StandardDictionary {
    pub fn installed() -> Result<Self> {
        let root = installed_dictionary_root()?;
        let documents = root.as_deref().map(|root| SpecTree::read(root).documents).unwrap_or_default();
        Ok(Self { root, prefixes: documents.iter().map(|document| document.prefix()).collect() })
    }

    /// The standard text at the place of a package document.
    fn text(&self, document: &SpecPath, library: &dyn SpecLibrary) -> Result<Option<Vec<u8>>> {
        let Some(root) = &self.root else {
            return Ok(library.standard_text(&document.to_string()).map_err(ManifestError::new)?.map(String::into_bytes));
        };
        let path = root.join(document.path());
        match path.is_file() {
            true => std::fs::read(&path).map(Some).map_err(|error| ManifestError::new(super::paths::os_error(&error, &path))),
            false => Ok(None),
        }
    }

    /// Fails with every violation of every root.
    pub fn validate(&self, roots: &[PathBuf], library: &dyn SpecLibrary) -> Result<()> {
        let mut violations = Vec::new();
        for root in roots {
            let found = self.violations(root, library)?;
            violations.extend(found.into_iter().map(|violation| format!("Package spec root {}: {violation}", root.display())));
        }
        if violations.is_empty() { Ok(()) } else { Err(ManifestError::new(violations.join("; "))) }
    }

    fn violations(&self, root: &Path, library: &dyn SpecLibrary) -> Result<Vec<String>> {
        let SpecTree { documents, problems: mut violations } = SpecTree::read(root);
        for document in &documents {
            violations.extend(identity_problem(root, document));
            let id = document.id();
            if let Some(standard) = self.text(document, library)? {
                let path = root.join(document.path());
                let text = std::fs::read(&path).map_err(|error| ManifestError::new(super::paths::os_error(&error, &path)))?;
                if text != standard {
                    violations.push(format!("{id} differs from the installed standard definition; \
                        a package spec root may contain a standard ID only as an identical copy"));
                }
                continue;
            }
            let prefix = document.prefix();
            if self.prefixes.contains(&prefix) {
                violations.push(format!("{id} uses the standard prefix {prefix}; use a vendor segment such as {}.<vendor>.*", document.kind()));
            }
        }
        if violations.is_empty() {
            // The checks above name the path of a problem. The runtime library
            // decides last, so no root passes that it refuses later.
            violations.extend(library.check_spec_root(root).err()
                .map(|reason| format!("the runtime core refuses this spec root when it prepares the codecs ({reason})")));
        }
        Ok(violations)
    }
}

/// The place of a document below its root:
/// `<tree>/<kind>/<segment>/.../<version>.yaml`.
struct SpecPath {
    /// At least four names. The last is the file name.
    names: Vec<String>,
}

impl SpecPath {
    fn new(relative: &Path) -> Option<Self> {
        let names = names(relative);
        (names.len() >= 4).then_some(Self { names })
    }

    fn path(&self) -> PathBuf {
        self.names.iter().collect()
    }

    fn tree(&self) -> &str {
        self.names.first().map_or("", String::as_str)
    }

    fn kind(&self) -> &str {
        self.names.get(1).map_or("", String::as_str)
    }

    fn prefix(&self) -> String {
        self.names.iter().skip(1).take(2).map(String::as_str).collect::<Vec<_>>().join(".")
    }

    /// The ID a document at this place must have.
    fn id(&self) -> String {
        let path = self.path().with_extension("");
        names(&path).into_iter().skip(1).collect::<Vec<_>>().join(".")
    }
}

impl std::fmt::Display for SpecPath {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.names.join("/"))
    }
}

fn names(path: &Path) -> Vec<String> {
    path.components().filter_map(|part| match part {
        Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
        _ => None,
    }).collect()
}

/// The documents below a spec root, and what makes the tree unusable.
///
/// The runtime library refuses a tree instead of skipping parts of it. So does
/// this walk: a directory that is reached twice, an entry that cannot be read,
/// a path that leaves the root, too many levels, or a misplaced document.
#[derive(Default)]
struct SpecTree {
    documents: Vec<SpecPath>,
    problems: Vec<String>,
}

impl SpecTree {
    fn read(root: &Path) -> Self {
        let mut tree = Self::default();
        match root.canonicalize() {
            Err(error) => tree.problems.push(format!("cannot be read: {}", failure(&error, root))),
            Ok(base) => {
                let mut seen = HashMap::new();
                for name in SPEC_DOCUMENT_TREES {
                    // A broken link counts as present, and is then a problem.
                    if root.join(name).symlink_metadata().is_ok() {
                        tree.walk(root, &base, Path::new(name), 0, &mut seen);
                    }
                }
            }
        }
        tree
    }

    fn walk(&mut self, root: &Path, base: &Path, relative: &Path, depth: usize, seen: &mut HashMap<PathBuf, PathBuf>) {
        let (directory, shown) = (root.join(relative), relative.display());
        if depth > MAX_SPEC_TREE_DEPTH {
            return self.problems.push(format!("{shown} is nested deeper than {MAX_SPEC_TREE_DEPTH} directories"));
        }
        let real = match directory.canonicalize() {
            Ok(real) => real,
            Err(error) => return self.problems.push(format!("{shown} cannot be read: {}", failure(&error, &directory))),
        };
        if !real.starts_with(base) {
            return self.problems.push(format!("{shown} leads outside the package spec root"));
        }
        if let Some(first) = seen.get(&real) {
            return self.problems.push(format!(
                "{shown} is the same directory as {}; spec directories must not alias each other", first.display()));
        }
        seen.insert(real, relative.into());
        let entries = std::fs::read_dir(&directory).and_then(|entries| entries.map(|entry| Ok(entry?.file_name())).collect::<std::io::Result<Vec<_>>>());
        let mut entries = match entries {
            Ok(entries) => entries,
            Err(error) => return self.problems.push(format!("{shown} cannot be read: {}", reason(&error))),
        };
        entries.sort();
        let mut directories = Vec::new();
        let mut documents = Vec::new();
        for entry in entries {
            let child = relative.join(&entry);
            match std::fs::metadata(root.join(&child)) {
                Err(error) => self.problems.push(format!("{} cannot be read: {}", child.display(), reason(&error))),
                Ok(metadata) if metadata.is_dir() => directories.push(child),
                Ok(metadata) if metadata.is_file() && entry.as_encoded_bytes().ends_with(b".yaml") => documents.push(child),
                Ok(_) => {}
            }
        }
        for child in documents {
            match SpecPath::new(&child) {
                Some(document) => self.documents.push(document),
                None => self.problems.push(format!("{} is not at <tree>/<kind>/<segment>/.../<version>.yaml", child.display())),
            }
        }
        for child in directories {
            self.walk(root, base, &child, depth + 1, seen);
        }
    }
}

/// Why a path cannot be resolved. A loop of links has its own words in Python.
fn failure(error: &std::io::Error, path: &Path) -> String {
    const TOO_MANY_LINKS: i32 = 40;
    match error.raw_os_error() {
        Some(TOO_MANY_LINKS) => format!("Symlink loop from {}", repr_path(path)),
        _ => reason(error),
    }
}

/// Why the `id` of a document does not fit its place. The runtime library reads
/// every message, API and Action document, used or not, and refuses such a one.
fn identity_problem(root: &Path, document: &SpecPath) -> Option<String> {
    if !IDENTIFIED_TREES.contains(&document.tree()) {
        return None;
    }
    let parsed = std::fs::read_to_string(root.join(document.path())).ok().and_then(|text| yaml::tree(&text).ok());
    let Some((parsed, _)) = parsed else { return Some(format!("{document} is not a valid YAML document")) };
    let declared = python::as_mapping(&parsed).and_then(|entries| python::get(entries, "id")).and_then(python::as_text).map(python::strip);
    let Some(declared) = declared.filter(|id| !id.is_empty()) else { return Some(format!("{document} has no id")) };
    let expected = document.id();
    if declared != expected {
        return Some(format!("{document} declares id {declared}; a document at this path must declare {expected}"));
    }
    // A dot in the name of a directory or file gives the same ID, but the ID
    // then names another path.
    match relative_spec_path(document.tree(), declared) {
        Err(_) => Some(format!("{document} declares id {declared}, which names no document path")),
        Ok(path) if path != document.path() => Some(format!(
            "{document} is not at the path of id {declared}; a document with this id must be at {}", path.display())),
        Ok(_) => None,
    }
}
