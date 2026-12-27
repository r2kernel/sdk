//! Who may use a device: the subsystems that are bound to the Control
//! interfaces of a Gateway.
use std::collections::BTreeMap;

use serde_json::Value as JsonValue;

use crate::context::{Call, Context};
use crate::error::{Error, Result};
use crate::manifest::BindingReference;
use crate::role::Gateway;
use crate::runtime::Runtime;

/// The one subsystem that is bound to a Control interface of a Gateway, with
/// the registrations and the binding that make it the owner now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BoundControlAuthority {
    /// The subsystem that is bound.
    pub source: String,
    /// The requirement of the owner, such as `component.odometry.imu`.
    pub source_reference: String,
    /// The provided interface of this Gateway.
    pub interface: String,
    /// `None` when Control does not prove the identity of callers.
    pub peer: Option<String>,
    /// The session of the owner with Control.
    pub source_session: Option<String>,
    /// The session of this Gateway with Control.
    pub target_session: Option<String>,
    /// The registration of the owner.
    pub source_registration: Option<String>,
    /// The registration of this Gateway.
    pub target_registration: Option<String>,
    /// Changes whenever an operator changes the bindings.
    pub binding_revision: Option<String>,
}

/// A provided interface and its name in bindings, `subsystem.interface`.
struct Port<'a> {
    subsystem: &'a str,
    interface: &'a str,
    target: String,
}

fn text<'a>(row: &'a JsonValue, key: &str) -> Option<&'a str> {
    row[key].as_str().map(str::trim).filter(|text| !text.is_empty())
}

impl Port<'_> {
    /// The source of `row` when it is a binding to this port, as its reference
    /// and the name of its subsystem.
    fn read_source(&self, row: &JsonValue, index: usize) -> Result<Option<(String, String)>> {
        let refuse = |message: String| Err(Error::Runtime(message));
        let Some(target) = text(row, "target") else {
            if row["target"].is_string() && row["state"] == "unbound" && row["explicit_unbound"] == true {
                return Ok(None);
            }
            return refuse(format!("Runtime binding status contains a binding without a valid target at index {index}"));
        };
        let names_this = row["target_subsystem"] == self.subsystem && row["provider_interface"] == self.interface;
        if target != self.target && !names_this {
            return Ok(None);
        }
        let refuse = |reason: String| refuse(format!("Runtime binding for gateway Control interface {} {reason}", self.target));
        let inconsistent = |what: &str| refuse(format!("has inconsistent {what}"));
        if target != self.target {
            return inconsistent("target metadata");
        }
        if !row["target_subsystem"].is_null() && row["target_subsystem"] != self.subsystem {
            return inconsistent("target subsystem");
        }
        if row["provider_interface"] != self.interface {
            return inconsistent("provider interface");
        }
        if row["state"] != "bound" {
            return refuse(format!("is not bound (state={})", row["state"]));
        }
        let Some(subsystem) = text(row, "source_subsystem") else { return refuse("has no valid source subsystem".into()) };
        let Some(reference) = text(row, "source") else { return refuse("has no valid source reference".into()) };
        let Ok(source) = BindingReference::parse(reference, "source") else {
            return refuse("has an invalid source reference".into());
        };
        if source.subsystem != subsystem {
            return inconsistent("source metadata");
        }
        if !row["requirement"].is_null() && row["requirement"] != source.interface.as_str() {
            return inconsistent("source requirement");
        }
        Ok(Some((source.format(), source.subsystem)))
    }
}

impl Runtime {
    fn control_port_of<'a>(&'a self, interface: &'a str) -> Result<Port<'a>> {
        let interface = interface.trim();
        if interface.is_empty() {
            return Err(Error::Contract("Gateway Control provider interface must be a non-empty string".into()));
        }
        let target = format!("{}.{interface}", self.name);
        if !self.package.manifest.provides.contains_key(interface) {
            return Err(Error::Contract(format!("Gateway Control provider interface is not declared: {target}")));
        }
        Ok(Port { subsystem: &self.name, interface, target })
    }

    fn bound_control_sessions(&self, interface: &str) -> Result<BTreeMap<String, String>> {
        let port = self.control_port_of(interface)?;
        let refuse = |reason: &str| Err(Error::Runtime(
            format!("Runtime binding status {reason} for gateway Control target {}", port.target)));
        let status = match self.ask_binding_status() {
            Ok(status) => status,
            Err(error) => return Err(Error::Runtime(format!(
                "Runtime binding status is unavailable for gateway Control target {}: {error}", port.target))),
        };
        if status["ok"] != true || status["res"] != "ok" {
            return refuse("is unsuccessful or malformed");
        }
        let Some(rows) = status["bindings"].as_array() else { return refuse("has no structured bindings list") };
        let mut sources = BTreeMap::new();
        for (index, row) in rows.iter().enumerate() {
            if !row.is_object() {
                return Err(Error::Runtime(format!("Runtime binding status contains a malformed binding at index {index}")));
            }
            let Some((reference, subsystem)) = port.read_source(row, index)? else { continue };
            if sources.insert(reference.clone(), subsystem).is_some() {
                return Err(Error::Runtime(format!(
                    "Ambiguous runtime bindings for gateway Control interface {}: duplicate source reference {reference}",
                    port.target)));
            }
        }
        Ok(sources)
    }

    fn bound_control_authority(&self, interface: &str) -> Result<BoundControlAuthority> {
        let port = self.control_port_of(interface)?;
        let refuse = |reason: &str| Err(Error::Runtime(format!("{reason} for {}", port.target)));
        let status = self.ask_binding_status()?;
        if status["ok"] != true || status["res"] != "ok" {
            return refuse("Runtime binding authority is unavailable");
        }
        let Some(rows) = status["bindings"].as_array() else {
            return refuse("Runtime binding authority has no structured binding list");
        };
        let owners: Vec<&JsonValue> = rows.iter().filter(|row| row["target"] == port.target.as_str()).collect();
        let row = match owners[..] {
            [row] if row["state"] == "bound" => row,
            _ => return refuse("Gateway Control authority is missing or ambiguous"),
        };
        let (Some(source), Some(reference)) = (row["source_subsystem"].as_str(), row["source"].as_str()) else {
            return refuse("Gateway Control authority has inconsistent source metadata");
        };
        if BindingReference::parse(reference, "binding authority source")?.subsystem != source {
            return refuse("Gateway Control authority has inconsistent source metadata");
        }
        let field = |key: &str| row[key].as_str().map(str::to_string);
        Ok(BoundControlAuthority {
            source: source.into(),
            source_reference: reference.into(),
            interface: port.interface.into(),
            peer: field("source_peer_id"),
            source_session: field("source_session_id"),
            target_session: field("target_session_id"),
            source_registration: field("source_registration_revision"),
            target_registration: field("target_registration_revision"),
            binding_revision: field("binding_revision"),
        })
    }
}

/// Each of these methods asks Control for the bindings of this moment. A bound
/// subsystem is allowed to send requests; it does not have to be running.
impl Context<Gateway> {
    /// The subsystems that are bound to the provided `interface`, by the name
    /// of their requirement, such as `component.odometry.imu`.
    pub fn bound_control_sessions(&self, interface: &str) -> Result<BTreeMap<String, String>> {
        self.runtime.bound_control_sessions(interface)
    }

    /// The only subsystem that is bound to `interface`. None or several is an error.
    pub fn bound_control_owner(&self, interface: &str) -> Result<String> {
        let sources = self.bound_control_sessions(interface)?;
        let (target, count) = (format!("{}.{}", self.name(), interface.trim()), sources.len());
        match sources.into_values().next() {
            None => Err(Error::refused("", format!("No active runtime binding targets gateway Control interface {target}"))),
            Some(owner) if count == 1 => Ok(owner),
            Some(_) => Err(Error::refused("", format!(
                "Ambiguous runtime bindings target gateway Control interface {target}: found {count} source references"))),
        }
    }

    /// The requirement by which the subsystem `source` is bound to `interface`.
    /// Refuses a subsystem without such a binding; a handler returns this error
    /// to its caller.
    pub fn bound_control_session(&self, interface: &str, source: &str) -> Result<String> {
        let source = source.trim();
        if source.is_empty() {
            return Err(Error::refused("", "Gateway Control source subsystem must be a non-empty string"));
        }
        let target = format!("{}.{}", self.name(), interface.trim());
        let references: Vec<String> = self.bound_control_sessions(interface)?.into_iter()
            .filter(|(_, subsystem)| subsystem == source).map(|(reference, _)| reference).collect();
        match &references[..] {
            [reference] => Ok(reference.clone()),
            [] => Err(Error::refused("", format!(
                "No runtime binding from source subsystem {source} targets gateway Control interface {target}"))),
            several => Err(Error::refused("", format!(
                "Ambiguous runtime bindings from source subsystem {source} target gateway Control interface {target}: \
                 found {} source references", several.len()))),
        }
    }

    /// The owner of `interface` with its registration and binding.
    pub fn bound_control_authority(&self, interface: &str) -> Result<BoundControlAuthority> {
        self.runtime.bound_control_authority(interface)
    }

    /// Refuses `call` unless it comes from the owner of `interface`. When
    /// Control proves callers, the registration and the binding must be those
    /// of this moment, so a request from before a change is refused as well.
    pub fn validate_control_authority(&self, interface: &str, call: &Call<Gateway>) -> Result<BoundControlAuthority> {
        let owner = self.bound_control_authority(interface)?;
        if call.source_subsystem() != owner.source {
            return Err(Error::refused("", format!("{interface} source is bound to {}; received Control request from {}",
                owner.source, call.source_subsystem())));
        }
        let same = |expected: &Option<String>, actual: &str| expected.as_deref() == Some(actual);
        let is_proven = owner.peer.is_none() || call.source_authority().is_some_and(|proven| {
            proven.source == owner.source
                && proven.source_reference == owner.source_reference
                && proven.interface == owner.interface
                && same(&owner.peer, &proven.peer)
                && same(&owner.source_session, &proven.source_session)
                && same(&owner.target_session, &proven.target_session)
                && same(&owner.source_registration, &proven.source_registration)
                && same(&owner.target_registration, &proven.target_registration)
                && same(&owner.binding_revision, &proven.binding_revision)
        });
        if !is_proven {
            return Err(Error::refused("",
                "Authenticated Control registration or binding epoch does not match the bound owner"));
        }
        Ok(owner)
    }
}

#[cfg(test)]
#[path = "gateway_tests.rs"]
mod tests;
