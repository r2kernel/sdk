//! What the files and the launcher say about a subsystem: its manifest, the
//! deployment it belongs to and the bindings it starts with.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value as JsonValue};

use crate::error::{Error, Result};
use crate::logger::Logger;
use crate::manifest::{
    caller_package_spec_roots, unresolved_interface_warnings, BindingReference, DeploymentManifest, InterfaceDeclaration,
    ManifestLoader, OrderedMap, ProvidedFramePort, RuntimeEndpoints, RuntimeLibrary, SubsystemManifest,
};
use crate::message::Message;
use crate::subsystem::Options;

const LOG_ID: &str = "Lifecycle";
const BINDINGS_ENV: &str = "R2KERNEL_BINDINGS";

pub(crate) struct Package {
    pub manifest: SubsystemManifest,
    pub deployment: Option<DeploymentManifest>,
    /// Requirement to provider.
    pub launch_bindings: BTreeMap<String, BindingReference>,
    /// Endpoint kind to the names that may be registered.
    endpoints: OrderedMap<String, Vec<String>>,
    /// Published topic to the frames in its messages.
    frames: OrderedMap<String, Vec<ProvidedFramePort>>,
    /// The part of the status that only depends on these files.
    status: Map<String, JsonValue>,
}

impl Package {
    /// Reads the files of the subsystem `options` for a program with `role`.
    pub fn load(options: &Options, user_data_path: &Path, role: &str, log: &Logger) -> Result<Self> {
        let name = &options.name;
        let loader = ManifestLoader::new(&RuntimeLibrary)?;
        loader.validate_package_spec_roots(&caller_package_spec_roots()?)?;
        let manifest = loader.load_required_subsystem_manifest(name, user_data_path, options.manifest_path.as_deref())?;
        if manifest.role != role {
            return Err(Error::Manifest(format!(
                "Subsystem {name} requires subsystem.role '{role}', but manifest {} declares '{}'",
                manifest.path.display(), manifest.role)));
        }
        let environment = std::env::var(BINDINGS_ENV).unwrap_or_default();
        let launch_bindings = read_launch_bindings(&manifest, &options.launch_bindings, &environment)?;
        let deployment = loader.load_deployment_manifest_if_needed(&manifest, options.deployment_manifest_path.as_deref())?;
        for warning in deployment.iter().flat_map(unresolved_interface_warnings) {
            log.warning(LOG_ID, warning);
        }
        let status = match loader.subsystem_manifest_status_payload(&manifest, deployment.as_ref(), &launch_bindings)? {
            JsonValue::Object(status) => status,
            _ => Map::new(),
        };
        let package = Self {
            endpoints: loader.allowed_runtime_endpoints(&manifest)?,
            frames: loader.provided_frame_ports(&manifest, None)?,
            manifest, deployment, launch_bindings, status,
        };
        let missing = package.missing_bindings();
        if !missing.is_empty() {
            log.warning(LOG_ID, format!("Subsystem {name} is waiting for runtime binding(s): {}", missing.join(", ")));
        }
        Ok(package)
    }

    /// Required interfaces that nothing connects before an operator does.
    pub fn missing_bindings(&self) -> Vec<&str> {
        if self.deployment.is_some() {
            return Vec::new();
        }
        self.manifest.requires.iter()
            .filter(|(name, declaration)| declaration.required && !self.launch_bindings.contains_key(*name))
            .map(|(name, _)| name.as_str()).collect()
    }

    /// The names of one kind of endpoint: `publishes`, `subscribes`,
    /// `controls`, `procedures` or `operations`.
    pub fn endpoints(&self, kind: &str) -> &[String] {
        self.endpoints.get(kind).map_or(&[], Vec::as_slice)
    }

    /// Refuses an endpoint that the manifest and its contracts do not have.
    pub fn check_endpoint(&self, kind: &str, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            return Err(Error::Contract(format!("{kind} endpoint name is required")));
        }
        if self.endpoints(kind).iter().any(|known| known == name) {
            return Ok(());
        }
        Err(Error::Contract(format!(
            "Runtime endpoint is not declared by subsystem manifest or R2Kernel spec contract: {}.{kind}.{name}. \
             Public interfaces must use endpoints from their referenced R2Kernel spec; \
             private endpoints must be declared with visibility: internal in subsystem.yaml. \
             Use payload fields, not dynamic endpoint names, for request_id, operation_id, object_id, or task_id.",
            self.manifest.name)))
    }

    /// See [`ManifestLoader::validate_raw_control`].
    pub fn check_raw_control(&self, topic: &str) -> Result<()> {
        ManifestLoader::new(&RuntimeLibrary)?.validate_raw_control(&self.manifest, topic)
            .map_err(|error| Error::Contract(error.to_string()))
    }

    /// Refuses a missing endpoint of a provided interface.
    pub fn check_registered(&self, registered: &RuntimeEndpoints) -> Result<()> {
        let issues = ManifestLoader::new(&RuntimeLibrary)?.validate_runtime_endpoints(&self.manifest, registered)?;
        if issues.is_empty() {
            return Ok(());
        }
        Err(Error::Contract(issues.into_iter().map(|issue| issue.message).collect::<Vec<_>>().join("; ")))
    }

    /// The messages of the Actions that the manifest names.
    pub fn action_messages(&self) -> Result<BTreeSet<String>> {
        if self.manifest.action_hashes.is_empty() {
            return Ok(BTreeSet::new());
        }
        Ok(ManifestLoader::new(&RuntimeLibrary)?.action_messages(&self.manifest)?)
    }

    /// The contracts whose messages this subsystem must know: those of its
    /// interfaces, except for names that only private wiring uses.
    pub fn message_contracts(&self) -> Vec<&str> {
        let is_public = |declaration: &&InterfaceDeclaration| {
            declaration.visibility != "internal"
                || ["api.", "component."].iter().any(|prefix| declaration.contract.starts_with(prefix))
        };
        let SubsystemManifest { provides, requires, exports, .. } = &self.manifest;
        provides.values().chain(requires.values()).filter(is_public).map(|declaration| declaration.contract.as_str())
            .chain(exports.values().map(|export| export.contract.as_str())).collect()
    }

    /// The line that tells what the requirements were connected to at the start.
    pub fn binding_summary(&self) -> Option<String> {
        let (what, bindings) = match &self.deployment {
            Some(deployment) => ("Binding", crate::manifest::validate_required_bindings_for_subsystem(&self.manifest, deployment)
                .unwrap_or_default().into_iter()
                .map(|bound| format!("{}->{}.{}", bound.requirement, bound.target_subsystem, bound.provider_interface)).collect()),
            None => ("Launch binding", self.launch_bindings.iter()
                .map(|(requirement, target)| format!("{requirement}->{}", target.format())).collect::<Vec<_>>()),
        };
        (!bindings.is_empty()).then(|| format!("{what} validation passed [{}]", bindings.join(", ")))
    }

    /// Refuses a sample whose frames are not those of the spatial ports.
    pub fn check_frames<M: Message>(&self, topic: &str, message: &M) -> Result<()> {
        for port in self.frames.get(topic).into_iter().flatten() {
            let ProvidedFramePort { field, port, frame, contract } = port;
            match message.text_field(field) {
                Some(actual) if actual != frame => return Err(Error::Contract(format!(
                    "frame_mismatch: {topic}.{field} is '{actual}', but spatial port '{port}' has frame '{frame}' \
                     ({contract}); the sample was not published"))),
                _ => {}
            }
        }
        Ok(())
    }

    /// Adds the manifest and its bindings to a status. A subsystem without a
    /// required binding waits, unless it failed.
    pub fn complete_status(&self, status: &mut JsonValue) {
        for (key, value) in &self.status {
            status[key] = value.clone();
        }
        if self.status.contains_key("binding_errors") && status["lifecycle"] != "Error" {
            status["lifecycle"] = "WaitingBinding".into();
        }
    }
}

/// The bindings of the program and of `R2KERNEL_BINDINGS`, a JSON object from
/// the launcher that replaces them.
fn read_launch_bindings(
    manifest: &SubsystemManifest, options: &BTreeMap<String, String>, environment: &str,
) -> Result<BTreeMap<String, BindingReference>> {
    let environment = match environment.trim() {
        "" => Map::new(),
        text => match serde_json::from_str(text) {
            Ok(JsonValue::Object(bindings)) => bindings,
            Ok(_) => return Err(Error::Config(format!("{BINDINGS_ENV} must be a JSON object"))),
            Err(error) => return Err(Error::Config(format!("{BINDINGS_ENV} must be a JSON object: {error}"))),
        },
    };
    let mut bindings = BTreeMap::new();
    let mut add = |source: &str, requirement: &str, target: &str| {
        let requirement = requirement.trim();
        if requirement.is_empty() {
            return Err(Error::Config(format!("{source} contains an empty requirement name")));
        }
        if !manifest.requires.contains_key(requirement) {
            return Err(Error::Config(format!("{source} references unknown required interface for {}: {requirement}", manifest.name)));
        }
        bindings.insert(requirement.to_string(), BindingReference::parse(target, &format!("{source}.{requirement}"))?);
        Ok(())
    };
    for (requirement, target) in options {
        add("launch_bindings", requirement, target)?;
    }
    for (requirement, target) in &environment {
        add(BINDINGS_ENV, requirement, target.as_str().unwrap_or_default())?;
    }
    Ok(bindings)
}

#[cfg(test)]
#[path = "package_tests.rs"]
mod tests;
