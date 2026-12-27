//! What is wrong with a spec directory, and where.
use std::fmt;
use std::path::{Path, PathBuf};

/// Why the message types could not be generated. Shown as text it names the
/// file and, where they apply, the message and the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    file: PathBuf,
    message: Option<String>,
    field: Option<String>,
    reason: String,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: ", self.file.display())?;
        match (&self.message, &self.field) {
            (Some(message), Some(field)) => write!(formatter, "message {message}, field {field}: ")?,
            (Some(message), None) => write!(formatter, "message {message}: ")?,
            _ => {}
        }
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for Error {}

/// The place a check looks at.
#[derive(Clone, Copy)]
pub(crate) struct At<'a> {
    file: &'a Path,
    message: Option<&'a str>,
    field: Option<&'a str>,
}

impl<'a> At<'a> {
    pub fn file(file: &'a Path) -> Self {
        Self { file, message: None, field: None }
    }
    pub fn message(self, name: &'a str) -> Self {
        Self { message: Some(name), field: None, ..self }
    }
    pub fn field(self, name: &'a str) -> Self {
        Self { field: Some(name), ..self }
    }
    pub fn error(self, reason: impl Into<String>) -> Error {
        Error {
            file: self.file.into(),
            message: self.message.map(str::to_string),
            field: self.field.map(str::to_string),
            reason: reason.into(),
        }
    }
}
