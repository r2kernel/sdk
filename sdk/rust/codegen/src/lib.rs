//! Rust types for the messages of your own spec files.
//!
//! Every message of a spec directory becomes a struct with public fields. This
//! needs only the files: a PC without R2Kernel can build the program.
//!
//! `Cargo.toml` (both crates come with the SDK sources):
//!
//! ```toml
//! [dependencies]
//! r2kernel = { path = "<sdk>/rust" }
//!
//! [build-dependencies]
//! r2kernel-build = { path = "<sdk>/rust/codegen" }
//! ```
//!
//! `build.rs`:
//!
//! ```no_run
//! fn main() {
//!     r2kernel_build::messages("spec").generate();
//! }
//! ```
//!
//! `src/main.rs`:
//!
//! ```ignore
//! r2kernel::include_messages!();
//!
//! use msg::acme::gripper::v1::GripperState;
//! ```
//!
//! # Names
//!
//! - The module path is the namespace: `msg.acme.gripper.v1/GripperState` in
//!   `spec/messages/msg/acme/gripper/v1.yaml` becomes
//!   `msg::acme::gripper::v1::GripperState`.
//! - Messages that an API contract declares itself are in the module of the
//!   contract, such as `api::acme::gripper::v1`. An endpoint with `args` has its
//!   arguments there as one message: `move_to` gets `MoveToArgs`.
//! - A name that is a Rust keyword becomes a raw identifier: `r#type`.
//!   Characters that Rust does not allow become `_`, a leading digit gets a `_`
//!   in front, and `self`, `super` and `crate` get one at the end. The
//!   documentation of the type then shows the dictionary name. Two names that
//!   become the same are an error.
//!
//! # Types
//!
//! | Dictionary | Rust |
//! |---|---|
//! | `bool`, `uint8`, `uint16`, `uint32`, `int32`, `int64` | `bool`, `u8`, `u16`, `u32`, `i32`, `i64` |
//! | `float32`, `float64` | `f32`, `f64` |
//! | `string` | `String` |
//! | `bytes` | `r2kernel::message::Bytes` |
//! | `vector<T>` | `Vec<T>` |
//! | `array<T, N>` | `[T; N]` |
//! | an optional field | `Option<T>` |
//! | a standard message | `r2kernel::msg::...` |
//!
//! Only a message without required fields has a `Default`. The dictionary has no
//! default for a required field, so the compiler reports one that was forgotten.
// The example above is a whole build.rs.
#![allow(clippy::needless_doctest_main)]

use std::path::{Path, PathBuf};

mod dictionary;
mod docs;
mod error;
mod names;
mod render;
mod schema;
#[doc(hidden)]
pub mod standard;
// The SDK reads its files with the same code. This crate does not use all of it.
#[allow(dead_code)]
#[path = "../../src/yaml.rs"]
mod yaml;

#[cfg(test)]
mod tests;

pub use error::Error;

/// Generates the types of the messages in the spec directory `spec`, the one
/// that contains `messages` and `apis`. The path starts at the package.
pub fn messages(spec: impl AsRef<Path>) -> Messages {
    Messages { roots: vec![spec.as_ref().into()] }
}

/// The spec directories to generate types from. Made by [`messages`].
#[derive(Debug, Clone)]
#[must_use = "call generate()"]
pub struct Messages {
    roots: Vec<PathBuf>,
}

impl Messages {
    /// Adds a spec directory that the first one refers to, such as one shared
    /// by several packages. Its messages get types in this crate too. The
    /// standard messages are always known.
    pub fn uses(mut self, spec: impl AsRef<Path>) -> Self {
        self.roots.push(spec.as_ref().into());
        self
    }

    /// Writes the file that `r2kernel::include_messages!()` includes, and tells
    /// Cargo to run the build script again after a change of the spec files.
    ///
    /// For use in `build.rs`: an error is reported to Cargo and ends the build.
    pub fn generate(self) {
        for root in &self.roots {
            println!("cargo::rerun-if-changed={}", root.display());
        }
        let result = self.source().map_err(|error| error.to_string()).and_then(|source| {
            let directory = std::env::var_os("OUT_DIR").ok_or("OUT_DIR is not set; call generate() in build.rs")?;
            let file = Path::new(&directory).join("r2kernel_messages.rs");
            std::fs::write(&file, source).map_err(|error| format!("cannot write {}: {error}", file.display()))
        });
        if let Err(error) = result {
            println!("cargo::error={}", error.replace('\n', " "));
            std::process::exit(1);
        }
    }

    /// The generated source, for a build script that handles errors itself.
    pub fn source(&self) -> Result<String, Error> {
        let dictionary = dictionary::Dictionary::read(&self.roots, Some(standard::Standard::shipped()?))?;
        let tree = render::Module::tree(&dictionary)?;
        Ok(render::Renderer { dictionary: &dictionary, home: render::Home::User }.file(&tree))
    }
}
