//! The one connection of this module to the rest of the crate.
use std::path::Path;
use std::sync::OnceLock;

use super::model::ManifestError;
use crate::library::{LibraryError, LibraryResult};
use crate::prepared_codec::PreparedSchemaContext;

/// What the manifest rules need from the runtime library.
pub trait SpecLibrary {
    /// The text of a document of the standard dictionary. `relative_path` is
    /// its path below a spec root, such as `apis/api/platform/v1.yaml`. `None`
    /// if the dictionary has no such document; an error if it cannot be read.
    fn standard_text(&self, relative_path: &str) -> Result<Option<String>, String>;

    /// Whether codecs can be prepared with the documents of a package spec
    /// root. The error is the reason of the refusal.
    fn check_spec_root(&self, root: &Path) -> Result<(), String>;
}

/// The installed runtime library.
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeLibrary;

impl RuntimeLibrary {
    fn standard() -> LibraryResult<&'static PreparedSchemaContext> {
        static STANDARD: OnceLock<LibraryResult<PreparedSchemaContext>> = OnceLock::new();
        STANDARD.get_or_init(|| PreparedSchemaContext::new(Some(Vec::new()))).as_ref().map_err(Clone::clone)
    }
}

impl SpecLibrary for RuntimeLibrary {
    fn standard_text(&self, relative_path: &str) -> Result<Option<String>, String> {
        match Self::standard().map_err(|error| error.to_string())?.spec_text(relative_path) {
            Ok(text) => Ok(Some(text)),
            // A path with a NUL byte names no document either.
            Err(LibraryError::NotFound | LibraryError::InvalidArgument) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    fn check_spec_root(&self, root: &Path) -> Result<(), String> {
        let status = match PreparedSchemaContext::new(Some(vec![root.to_path_buf()])) {
            Ok(_) => return Ok(()),
            Err(LibraryError::InvalidArgument) => -1,
            Err(LibraryError::NotFound) => -2,
            Err(LibraryError::SystemError) => -3,
            Err(error) => return Err(error.to_string()),
        };
        // The Python SDK reports the refusal in these words.
        Err(format!("Snapshot codec schemas failed (r2kernel-comm error {status})"))
    }
}

impl From<ManifestError> for crate::Error {
    fn from(error: ManifestError) -> Self {
        Self::Manifest(error.message().into())
    }
}
