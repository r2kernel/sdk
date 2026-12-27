//! Which contracts and endpoints a role may declare.
use std::rc::Rc;

use super::contracts::{Contracts, SpecError};
use super::interface::{Endpoint, InterfaceSpec};
use super::model::{unique, InterfaceDeclaration, ManifestError, SubsystemManifest, UNRESOLVED_VISIBILITY};
use super::ordered::OrderedMap;
use super::python::repr_text;
use super::Result;

pub(super) fn validate_role_endpoint_policy(manifest: &SubsystemManifest, contracts: &Contracts) -> Result<()> {
    let SubsystemManifest { name, role, .. } = manifest;
    if role == "compound" && !manifest.provides.is_empty() {
        return Err(ManifestError::new(format!("Compound subsystem {name} is declarative and cannot declare provides interfaces")));
    }
    let sections = [("provides", &manifest.provides), ("requires", &manifest.requires)];
    let declarations = || sections.iter()
        .flat_map(|(section, interfaces)| interfaces.iter().map(move |(name, declaration)| (*section, name, declaration)))
        .filter(|(_, _, declaration)| declaration.visibility != UNRESOLVED_VISIBILITY);
    if role == "gateway" {
        for (section, interface, declaration) in declarations() {
            validate_gateway_interface(declaration, &format!("{section}.{interface}"), contracts)?;
        }
    }
    if role == "compound" {
        for (interface, declaration) in manifest.requires.iter() {
            if !declaration.contract.starts_with("component.") {
                return Err(ManifestError::new(format!(
                    "Compound requirement {} must reference a component.* contract; got {}",
                    repr_text(interface), repr_text(&declaration.contract))));
            }
        }
    }
    if !matches!(role.as_str(), "app" | "compound") {
        return Ok(());
    }
    for (section, interface, declaration) in declarations() {
        let field_name = format!("{section}.{interface}");
        let refused = format!("Subsystem {name} with role {} cannot declare or consume", repr_text(role));
        if declaration.endpoints.get("controls").is_some_and(|controls| !controls.is_empty()) {
            return Err(ManifestError::new(format!("{refused} internal Control endpoints in {field_name}")));
        }
        let controls = control_endpoints(&declaration.contract, &field_name, contracts)?;
        // A compound may stand in front of a component with Control endpoints.
        let is_projected = role == "compound" && section == "requires" && declaration.contract.starts_with("component.");
        if !controls.is_empty() && !is_projected {
            return Err(ManifestError::new(format!(
                "{refused} Control endpoints through {field_name} ({}): {}", declaration.contract, controls.join(", "))));
        }
    }
    for (export_name, export) in manifest.exports.iter() {
        let controls = control_endpoints(&export.contract, &format!("exports.{export_name}"), contracts)?;
        if !controls.is_empty() {
            return Err(ManifestError::new(format!(
                "Compound subsystem {name} cannot export Control endpoints through exports.{export_name} ({}): {}",
                export.contract, controls.join(", "))));
        }
    }
    Ok(())
}

fn validate_gateway_interface(declaration: &InterfaceDeclaration, field_name: &str, contracts: &Contracts) -> Result<()> {
    let contract = &declaration.contract;
    let others = declaration.endpoints.iter()
        .filter(|(kind, endpoints)| *kind != "controls" && !endpoints.is_empty()).map(|(kind, _)| kind.as_str()).collect::<Vec<_>>();
    if !others.is_empty() {
        return Err(ManifestError::new(format!("Gateway may use only Control endpoints: {field_name} declares {}", others.join(", "))));
    }
    let is_public_kind = contract.starts_with("api.") || contract.starts_with("component.");
    if declaration.visibility == "internal" && !is_public_kind {
        if declaration.endpoints.get("controls").is_none_or(Vec::is_empty) {
            return Err(ManifestError::new(format!(
                "Gateway private contract {} in {field_name} requires explicit internal Control endpoints", repr_text(contract))));
        }
        return Ok(());
    }
    let apis = matching_api_contracts(contract, contracts)
        .and_then(|apis| match apis {
            None => Err(SpecError::Contract(format!("Unknown public contract kind: {}", repr_text(contract)))),
            Some(apis) if apis.is_empty() =>
                Err(SpecError::Contract(format!("Public contract {} does not expose any API contracts", repr_text(contract)))),
            Some(apis) => Ok(apis),
        })
        .map_err(|error| ManifestError::new(format!("Cannot inspect contract {} for Gateway {field_name}: {error}", repr_text(contract))))?;
    if apis.iter().all(|api| api.controls.is_empty()) {
        return Err(ManifestError::new(format!(
            "Gateway public contract {} in {field_name} must declare at least one Control endpoint", repr_text(contract))));
    }
    let events = unique(apis.iter().flat_map(|api| api.events.iter().map(|event| event.topic.clone())));
    let others = [events, names(&apis, |api| &api.procedures), names(&apis, |api| &api.operations)].concat();
    if !others.is_empty() {
        return Err(ManifestError::new(format!(
            "Gateway may use only Control endpoints: {field_name} ({contract}) also declares {}", others.join(", "))));
    }
    Ok(())
}

/// The names of one kind of endpoint of several APIs, each once.
fn names(apis: &[Rc<InterfaceSpec>], endpoints: impl Fn(&InterfaceSpec) -> &Vec<Endpoint>) -> Vec<String> {
    unique(apis.iter().flat_map(|api| endpoints(api).iter().map(|endpoint| endpoint.name.clone())))
}

/// The APIs of a public contract, or `None` for another kind of contract. The
/// ID in each document must be the ID by which it was found.
fn matching_api_contracts(contract: &str, contracts: &Contracts) -> Result<Option<Vec<Rc<InterfaceSpec>>>, SpecError> {
    let ids = if contract.starts_with("api.") {
        vec![contract.to_string()]
    } else if contract.starts_with("component.") {
        let component = contracts.component(contract)?;
        if component.id != contract {
            return Err(SpecError::Contract(format!(
                "Component spec id {} does not match referenced id {}", repr_text(&component.id), repr_text(contract))));
        }
        component.conformance_apis.clone()
    } else {
        return Ok(None);
    };
    ids.iter().map(|id| {
        let api = contracts.api(id)?;
        if api.id != *id {
            return Err(SpecError::Contract(format!("API spec id {} does not match referenced id {}", repr_text(&api.id), repr_text(id))));
        }
        Ok(api)
    }).collect::<Result<_, _>>().map(Some)
}

/// The Control endpoints of a contract. A contract that is missing or broken is
/// an error, so that it cannot hide them.
pub(super) fn control_endpoints(contract: &str, field_name: &str, contracts: &Contracts) -> Result<Vec<String>> {
    Ok(unique(control_specs(contract, field_name, contracts)?.into_iter().map(|endpoint| endpoint.name)))
}

/// Like [`control_endpoints`] with the messages of each endpoint.
pub(super) fn control_specs(contract: &str, field_name: &str, contracts: &Contracts) -> Result<Vec<Endpoint>> {
    let apis = matching_api_contracts(contract, contracts)
        .map_err(|error| ManifestError::new(format!("Cannot inspect contract {} for {field_name}: {error}", repr_text(contract))))?;
    Ok(apis.unwrap_or_default().iter().flat_map(|api| api.controls.clone()).collect())
}

/// Whether the dictionary has this `api.*` or `component.*` contract. A broken
/// API counts as unknown; a component that cannot be read at all is an error.
pub(super) fn is_known_public_contract(contract: &str, contracts: &Contracts) -> Result<bool> {
    let known = if contract.starts_with("component.") {
        contracts.component(contract).map(drop)
    } else if contract.starts_with("api.") {
        contracts.api(contract).map(drop).map_err(|error| match error {
            SpecError::Unavailable(_) => error,
            other => SpecError::Contract(other.to_string()),
        })
    } else {
        return Ok(false);
    };
    match known {
        Ok(()) => Ok(true),
        Err(SpecError::Contract(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// The endpoint names of an interface by kind. Internal interfaces list them;
/// the others take them from the contract.
pub(super) fn interface_endpoint_names(declaration: &InterfaceDeclaration, kind: &str, contracts: &Contracts) -> Result<Vec<String>> {
    if let Some(endpoints) = declaration.endpoints.get(kind).filter(|endpoints| !endpoints.is_empty()) {
        return Ok(endpoints.clone());
    }
    if declaration.visibility != "public" {
        return Ok(Vec::new());
    }
    Ok(contract_endpoint_names(&declaration.contract, contracts)?.get(kind).cloned().unwrap_or_default())
}

fn contract_endpoint_names(contract: &str, contracts: &Contracts) -> Result<OrderedMap<&'static str, Vec<String>>> {
    let ids = if contract.starts_with("component.") {
        contracts.component(contract).map(|component| component.conformance_apis.clone())
    } else if contract.starts_with("api.") {
        Ok(vec![contract.to_string()])
    } else {
        Ok(Vec::new())
    };
    let apis = match ids.and_then(|ids| ids.iter().map(|id| contracts.api(id)).collect::<Result<Vec<_>, _>>()) {
        Ok(apis) => apis,
        // A missing contract is reported where it is declared.
        Err(SpecError::Contract(_)) => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let events = |direction| unique(apis.iter().flat_map(|api| api.events(direction)));
    Ok([
        ("publishes", events("publish")),
        ("subscribes", events("subscribe")),
        ("controls", names(&apis, |api| &api.controls)),
        ("procedures", names(&apis, |api| &api.procedures)),
        ("operations", names(&apis, |api| &api.operations)),
    ].into_iter().collect())
}
