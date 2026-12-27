//! R2Kernel SDK for robot subsystems in Rust.
//!
//! A subsystem implements [`Subsystem`] and uses its [`Context`] to publish
//! and receive Events, to provide and call Procedures and Operations, and, as
//! its [`role`] allows, to take part in Control cycles.
//!
//! The runtime library of an installed R2Kernel is opened when the program
//! starts; nothing is linked. Its folder is `$R2KERNEL_PREFIX/runtime/lib`,
//! `/opt/r2kernel/runtime/lib` by default.
#![warn(missing_docs)]

#[cfg(test)]
extern crate self as r2kernel;

mod admission;
mod bindings;
mod calls;
mod clock;
mod config;
mod context;
mod contract;
mod control;
mod control_frame;
mod control_registration;
mod control_runtime;
mod control_shm_memory;
mod declared;
mod error;
mod event_stream;
mod events;
mod frames;
#[cfg(test)]
mod fake_control;
mod gateway;
mod hex;
mod library;
mod lifecycle;
mod locked_memory;
mod logger;
pub mod manifest;
#[doc(hidden)]
pub mod message;
#[cfg(test)]
mod message_codec_tests;
mod message_macros;
#[allow(missing_docs)] // The spec files describe the fields.
#[rustfmt::skip]
pub mod msg;
mod notify;
mod operation;
mod operation_event;
mod operations;
mod package;
mod platform_task;
mod prepared_codec;
pub mod resource;
pub mod role;
mod runtime;
mod runtime_codecs;
mod sender;
mod serving;
mod shared_region;
mod source_topic;
mod start_limits;
mod subsystem;
mod sync;
mod timing;
mod upkeep;
mod worker;
mod yaml;

/// Compiles the example of the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

/// Result of the internal modules, whose errors get their kind at the edge.
pub(crate) type ClientResult<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub use calls::{Preparation, RawAnswer, Target};
pub use clock::{ClockSnapshot, ClockSource};
pub use context::{Call, Codec, Context, Event};
pub use error::{Error, Result};
pub use event_stream::EventBuffer;
pub use frames::{FrameLookup, FrameTransform};
pub use gateway::BoundControlAuthority;
pub use lifecycle::DeviceState;
pub use logger::{LogLevel, Logger};
pub use message::{Bytes, Message};
pub use operation::{
    OperationCall, OperationContent, OperationHandle, OperationState, OperationStatus, OperationUpdate,
};
pub use platform_task::{PlatformOptions, PlatformTask, PlatformTaskClient, PlatformTaskStatus};
pub use resource::ResourceBrokerClient;
pub use sender::{HostAuthority, SourceAuthority};
pub use subsystem::{run, Options, Running, Subsystem};
pub use timing::{CallOptions, ExecutionReport, LatePolicy, RequestTiming, TimedRequest, Timing, TimingSupport};
pub use worker::{WorkerPolicy, WorkerStatus};

/// JSON values in settings and messages of this crate's interface.
pub use serde_json;

/// Reads the dictionary without a subsystem. For the tests and tools of the
/// R2Kernel sources; not a part of the interface.
#[doc(hidden)]
pub mod dictionary {
    use std::path::PathBuf;

    use crate::prepared_codec::{PreparedRegistry, PreparedSchemaContext};
    use crate::{Codec, Result};

    fn open(roots: &[PathBuf]) -> Result<PreparedSchemaContext> {
        Ok(PreparedSchemaContext::new(Some(roots.to_vec()))?)
    }

    pub fn codec(roots: &[PathBuf], reference: &str) -> Result<Codec> {
        Codec::new(PreparedRegistry::new(open(roots)?).into(), reference)
    }

    pub fn control_topics(roots: &[PathBuf], api: &str) -> Result<Vec<String>> {
        let contract = crate::contract::load_api_contract_spec(api, &open(roots)?)?;
        Ok(contract.controls.into_iter().map(|control| control.topic).collect())
    }
}
