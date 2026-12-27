//! Bindings: which subsystem serves a requirement of the manifest.
//!
//! An operator changes them while the subsystem runs, so calls ask Control. The
//! files and the launcher only say how a robot starts.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value as JsonValue};

use crate::context::Context;
use crate::error::{Error, Result};
use crate::manifest::{BindingReference, BoundInterface, DeploymentManifest, InterfaceDeclaration, SubsystemManifest};
use crate::role::Role;
use crate::runtime::Runtime;

const LOG_ID: &str = "Lifecycle";
/// How long questions without a time limit of their own may take.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(1);

/// A requirement of this subsystem and what its manifest asks for.
struct Requirement<'a> {
    subsystem: &'a str,
    name: &'a str,
    declaration: &'a InterfaceDeclaration,
}

fn text<'a>(row: &'a JsonValue, key: &str) -> &'a str {
    row[key].as_str().unwrap_or("").trim()
}

impl Requirement<'_> {
    /// `subsystem.requirement`, as Control names the source of a binding.
    fn source(&self) -> String {
        format!("{}.{}", self.subsystem, self.name)
    }

    fn bound_to(&self, target: &str, interface: &str) -> BoundInterface {
        BoundInterface {
            requirement: self.name.into(),
            target_subsystem: target.into(),
            provider_interface: interface.into(),
            contract: self.declaration.contract.clone(),
        }
    }

    fn unbound(&self) -> Error {
        Error::NotBound(format!("Runtime binding is explicitly unbound: {}", self.source()))
    }

    /// The provider in a binding that Control returned.
    fn provider(&self, binding: &JsonValue) -> Result<BoundInterface> {
        let refuse = |reason: String| Err(Error::NotBound(format!("Runtime binding is not callable: {} {reason}", self.source())));
        match text(binding, "state") {
            "bound" => {}
            "" => return refuse("state=unknown".into()),
            state => return refuse(format!("state={state}")),
        }
        match (text(binding, "resolved_target_subsystem"), text(binding, "resolved_provider_interface")) {
            ("", _) | (_, "") => refuse("has no resolved provider target".into()),
            (target, interface) => Ok(self.bound_to(target, interface)),
        }
    }

    /// Reads the answer to `binding_resolve`. `None`: nobody connected the
    /// requirement, or Control does not know this subsystem yet.
    fn read_answer(&self, answer: &JsonValue) -> Result<Option<BoundInterface>> {
        let source = self.source();
        let refuse = |message: String| Err(Error::Runtime(message));
        let is_about_this = |row: &JsonValue, subsystem_key: &str| -> Result<()> {
            for (key, expected, what) in [(subsystem_key, self.subsystem, "subsystem"),
                                          ("requirement", self.name, "requirement"), ("source", &source, "source")] {
                if row[key] != expected {
                    return Err(Error::Runtime(format!("Runtime binding {what} mismatch for {source}")));
                }
            }
            Ok(())
        };
        let binding = &answer["binding"];
        let is_ok = answer["ok"].as_bool();
        match answer["res"].as_str().unwrap_or("") {
            "unbound" if is_ok == Some(false) && answer["runtime"] == true => {
                is_about_this(answer, "subsystem")?;
                Err(self.unbound())
            }
            "missing" if is_ok == Some(false) => {
                is_about_this(answer, "subsystem")?;
                match answer["reason"].as_str() {
                    Some("not_bound") if binding.is_null() => Ok(None),
                    Some("not_bound") =>
                        refuse(format!("Runtime binding resolve returned a malformed not_bound response for {source}")),
                    Some("source_registration_pending") => {
                        self.check_runtime_row(binding, "pending binding")?;
                        is_about_this(binding, "source_subsystem")?;
                        // A restarted subsystem asks before its first status; a binding
                        // to its previous registration is then registration_changed.
                        match text(binding, "state") {
                            "source_missing" | "source_role_missing" | "registration_changed" => Ok(None),
                            state => refuse(format!(
                                "Runtime binding pending response has unexpected state for {source}: {}",
                                if state.is_empty() { "unknown" } else { state })),
                        }
                    }
                    reason => refuse(format!("Runtime binding resolve failed for {source}: {}",
                        reason.or(answer["error"].as_str()).unwrap_or("unknown missing-binding reason"))),
                }
            }
            "ok" if is_ok == Some(true) => {
                self.check_runtime_row(binding, "binding")?;
                is_about_this(binding, "source_subsystem")?;
                let expected = self.declaration.contract.as_str();
                for (key, what) in [("required_contract", ""), ("contract", ""), ("provided_contract", " provider")] {
                    if binding[key] != expected {
                        return Err(Error::Contract(format!(
                            "Runtime binding{what} contract mismatch for {source}: expected {expected}, got {}", binding[key])));
                    }
                }
                self.provider(binding).map(Some)
            }
            kind => refuse(format!("Runtime binding resolve returned an invalid response for {source}: {}",
                ["reason", "error"].iter().find_map(|key| answer[*key].as_str()).unwrap_or(match kind {
                    "" => "unknown response",
                    kind => kind,
                }))),
        }
    }

    fn check_runtime_row(&self, binding: &JsonValue, what: &str) -> Result<()> {
        if !binding.is_object() {
            return Err(Error::Runtime(format!("Runtime binding resolve returned a malformed {what} for {}", self.source())));
        }
        if binding["runtime"] != true {
            return Err(Error::Runtime(format!("Runtime binding response is not marked runtime for {}", self.source())));
        }
        Ok(())
    }
}

impl Runtime {
    fn requirement<'a>(&'a self, name: &'a str) -> Result<Requirement<'a>> {
        match self.package.manifest.requires.get(name) {
            Some(declaration) => Ok(Requirement { subsystem: &self.name, name, declaration }),
            None => Err(Error::Contract(format!("Subsystem {} does not declare required interface: {name}", self.name))),
        }
    }

    fn ask_binding(&self, requirement: &str, deadline: Instant) -> Result<JsonValue> {
        self.orch.exchange_until(
            &json!({"cmd": "binding_resolve", "subsystem": self.name, "requirement": requirement}), deadline)
            .map_err(Error::from_internal)
    }

    /// The provider that Control names for `requirement`; `None` when nobody
    /// connected it yet.
    pub(crate) fn resolve_runtime_binding(&self, requirement: &str, deadline: Instant) -> Result<Option<BoundInterface>> {
        let requirement = self.requirement(requirement)?;
        let answer = match self.ask_binding(requirement.name, deadline) {
            Err(Error::Timeout(_)) => None,
            Err(error) => return Err(Error::Runtime(format!(
                "Runtime binding resolve failed for {}: {error}", requirement.source()))),
            Ok(answer) => Some(answer),
        };
        match answer.filter(|_| Instant::now() < deadline) {
            Some(answer) => requirement.read_answer(&answer),
            None => Err(Error::Timeout("Control binding resolution deadline exceeded".into())),
        }
    }

    /// The provider for a call: only Control decides.
    pub(crate) fn callable_binding(&self, requirement: &str, deadline: Instant) -> Result<BoundInterface> {
        self.resolve_runtime_binding(requirement, deadline)?
            .ok_or_else(|| Error::NotBound(format!("Runtime binding is not ready: {}.{requirement}", self.name)))
    }

    /// The provider that Control names, else the one of the launcher or the
    /// deployment.
    fn resolve_binding(&self, requirement: &str) -> Result<BoundInterface> {
        let requirement = self.requirement(requirement)?;
        match self.ask_binding(requirement.name, Instant::now() + ANSWER_TIMEOUT) {
            Err(error) => self.log.debug(LOG_ID, format!("Runtime binding resolve unavailable: {error}")),
            Ok(answer) if answer["res"] == "unbound" && answer["runtime"] == true => return Err(requirement.unbound()),
            Ok(answer) if answer["ok"] == true && answer["binding"].is_object() => {
                return requirement.provider(&answer["binding"]);
            }
            Ok(_) => {}
        }
        let launch = self.package.launch_bindings.get(requirement.name);
        match (&self.package.deployment, launch) {
            (Some(deployment), launch) => Ok(deployment.resolve(&self.name, requirement.name, launch)?),
            (None, Some(target)) => Ok(requirement.bound_to(&target.subsystem, &target.interface)),
            (None, None) => Err(Error::NotBound(format!("Required binding is missing: {}", requirement.source()))),
        }
    }

    pub(crate) fn ask_binding_status(&self) -> Result<JsonValue> {
        self.orch.exchange_until(&json!({"cmd": "binding_status", "subsystem": self.name}), Instant::now() + ANSWER_TIMEOUT)
            .map_err(Error::from_internal)
    }

    fn runtime_bindings(&self) -> BTreeMap<String, BindingReference> {
        let status = self.ask_binding_status().unwrap_or_else(|error| {
            self.log.debug(LOG_ID, format!("Runtime binding status unavailable: {error}"));
            JsonValue::Null
        });
        let mut bindings = BTreeMap::new();
        for row in status["bindings"].as_array().into_iter().flatten().filter(|row| row["source_subsystem"] == self.name.as_str()) {
            let (requirement, target) = (text(row, "requirement"), text(row, "target"));
            if target.is_empty() || !self.package.manifest.requires.contains_key(requirement) {
                continue;
            }
            match BindingReference::parse(target, &format!("runtime binding {}.{requirement}", self.name)) {
                Ok(target) => {
                    bindings.insert(requirement.to_string(), target);
                }
                Err(error) => self.log.warning(LOG_ID, format!("Ignoring invalid runtime binding: {error}")),
            }
        }
        bindings
    }

    /// Sends `binding_self_set` or `binding_self_unset`.
    fn change_own_binding(&self, command: &str, requirement: &str, target: Option<&str>, timeout: Duration) -> Result<JsonValue> {
        for (field, value) in [("requirement", Some(requirement)), ("target", target)] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(Error::Contract(format!("{command}: {field} must be a non-empty string")));
            }
        }
        let mut request = json!({
            "cmd": command, "subsystem": self.name, "session_id": self.orch.session_id(), "requirement": requirement,
        });
        if let Some(target) = target {
            request["target"] = target.into();
        }
        let answer = self.orch.exchange_until(&request, Instant::now() + timeout).map_err(|error| match Error::from_internal(error) {
            Error::Timeout(_) => Error::Timeout(format!("{command} deadline exceeded")),
            error => error,
        })?;
        let message = answer["error"].as_str().unwrap_or("");
        if answer["status"] == "error" {
            return Err(match message {
                "" => Error::refused("", format!("{command} returned an error without text")),
                message => Error::refused("", message),
            });
        }
        if answer["ok"] == false {
            return Err(Error::refused(answer["reason"].as_str().unwrap_or(""), message));
        }
        if answer["ok"] != true || answer["res"] != "ok" {
            return Err(Error::Runtime(format!("{command} returned an unexpected response: {answer}")));
        }
        Ok(answer)
    }
}

impl<R: Role> Context<R> {
    /// The manifest of this subsystem.
    pub fn subsystem_manifest(&self) -> &SubsystemManifest {
        &self.runtime.package.manifest
    }

    /// The deployment this subsystem was started in, if there is one.
    pub fn deployment_manifest(&self) -> Option<&DeploymentManifest> {
        self.runtime.package.deployment.as_ref()
    }

    /// The endpoints that this subsystem may register. `kind` is `publishes`,
    /// `subscribes`, `controls`, `procedures` or `operations`.
    pub fn declared_runtime_endpoints(&self, kind: &str) -> &[String] {
        self.runtime.package.endpoints(kind)
    }

    /// The bindings of the launcher and the command line.
    pub fn launch_bindings(&self) -> &BTreeMap<String, BindingReference> {
        &self.runtime.package.launch_bindings
    }

    /// The bindings that Control has now; empty when it does not answer.
    pub fn runtime_bindings(&self) -> BTreeMap<String, BindingReference> {
        self.runtime.runtime_bindings()
    }

    /// The bindings of the launcher, replaced by those that Control has.
    pub fn effective_bindings(&self) -> BTreeMap<String, BindingReference> {
        let mut bindings = self.launch_bindings().clone();
        bindings.extend(self.runtime_bindings());
        bindings
    }

    /// The provider of `requirement`: the one that Control has now, else the
    /// one of the launcher or the deployment. Calls use only the first.
    pub fn resolve_binding(&self, requirement: &str) -> Result<BoundInterface> {
        self.runtime.resolve_binding(requirement)
    }

    /// The name of the subsystem in [`resolve_binding`](Self::resolve_binding).
    pub fn binding_target(&self, requirement: &str) -> Result<String> {
        self.resolve_binding(requirement).map(|bound| bound.target_subsystem)
    }

    /// The provider that Control has now. `None` when nobody connected the
    /// requirement yet; a binding that cannot be called is an error.
    pub fn resolve_runtime_binding(&self, requirement: &str, timeout: Duration) -> Result<Option<BoundInterface>> {
        self.runtime.resolve_runtime_binding(requirement, Instant::now() + timeout)
    }

    /// Connects a requirement of this subsystem to `target`, written
    /// `subsystem.interface`. Control allows it only when its configuration has
    /// `control.self_binding.mode: local`. The binding ends with the
    /// registration of this subsystem; connect again in
    /// [`on_start`](crate::Subsystem::on_start). Returns the binding of Control.
    pub fn bind_requirement(&self, requirement: &str, target: &str, timeout: Duration) -> Result<JsonValue> {
        let mut answer = self.runtime.change_own_binding("binding_self_set", requirement, Some(target), timeout)?;
        match answer["binding"].take() {
            binding @ JsonValue::Object(_) => Ok(binding),
            _ => Err(Error::Runtime(format!("binding_self_set returned no binding row for {}.{requirement}", self.name()))),
        }
    }

    /// Removes a binding that [`bind_requirement`](Self::bind_requirement)
    /// made. Returns whether there was one; those of an operator stay.
    pub fn unbind_requirement(&self, requirement: &str, timeout: Duration) -> Result<bool> {
        let answer = self.runtime.change_own_binding("binding_self_unset", requirement, None, timeout)?;
        answer["removed"].as_bool().ok_or_else(|| Error::Runtime(format!(
            "binding_self_unset returned no removed flag for {}.{requirement}", self.name())))
    }
}

#[cfg(test)]
#[path = "bindings_tests.rs"]
mod tests;
