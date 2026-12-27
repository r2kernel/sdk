//! The interfaces of a subsystem: `provides`, `requires` and `exports`.
use std::path::Path;

use serde_json::Value;

use super::action::{parse_action_requirements, PLATFORM_API};
use super::contracts::{reject_capability_contract, Contracts};
use super::fields::string_mapping;
use super::model::{
    reject_unresolved, unknown_public_contract, ExportDeclaration, InterfaceDeclaration, ManifestError, INTERFACE_VISIBILITIES,
    UNRESOLVED_VISIBILITY,
};
use super::ordered::OrderedMap;
use super::policy::is_known_public_contract;
use super::python::{self, flag, get, get_true, key_text, repr_text, stripped, text_field, text_field_or};
use super::Result;
use crate::yaml::Tree;

fn refuse<T>(message: String) -> Result<T> {
    Err(ManifestError::new(message))
}

/// The interfaces of a section, which is `provides` or `requires`.
///
/// `deployed` means that a deployment lists the subsystem. Its package, and with
/// it the contracts that only this package has, may then be unreadable here. An
/// unknown public contract marks a provided interface or an optional
/// requirement as unresolved, and only a binding to it fails.
pub(super) fn parse_interface_declarations(
    value: Option<&Tree>,
    section: &str,
    deployed: bool,
    contracts: &Contracts,
) -> Result<OrderedMap<String, InterfaceDeclaration>> {
    let mut declarations = OrderedMap::new();
    let Some(value) = value else { return Ok(declarations) };
    let Some(entries) = python::as_mapping(value) else { return refuse(format!("{section} must be a mapping")) };
    for (key, declaration) in entries {
        let name = key_text(key);
        if name.is_empty() {
            return refuse(format!("{section} contains an empty interface name"));
        }
        declarations.insert(name.clone(), parse_interface_declaration(name, declaration, section, deployed, contracts)?);
    }
    Ok(declarations)
}

fn parse_interface_declaration(name: String, value: &Tree, section: &str, deployed: bool, contracts: &Contracts) -> Result<InterfaceDeclaration> {
    let field_name = format!("{section}.{name}");
    let (contract, declared) = match value {
        Tree::Value(Value::String(contract)) => (python::strip(contract).to_string(), &[][..]),
        Tree::Mapping(declared) => {
            if get(declared, "capability").is_some() {
                return refuse(format!(
                    "{field_name} field `capability` is not supported; capability contracts were removed, \
                     declare an api.* or component.* contract"));
            }
            (text_field(declared, "contract"), declared.as_slice())
        }
        _ => return refuse(format!("{field_name} must be a contract string or mapping")),
    };
    if contract.is_empty() {
        return refuse(format!("{field_name} is missing contract"));
    }
    let actions = if section == "requires" && contract == PLATFORM_API {
        if get(declared, "required").is_some_and(|required| !matches!(required, Tree::Value(Value::Bool(_)))) {
            return refuse(format!("{field_name}.required must be a boolean"));
        }
        Some(parse_action_requirements(get(declared, "actions"), &format!("{field_name}.actions"))?)
    } else if get(declared, "actions").is_some() {
        return refuse(format!("{field_name}.actions is only valid on an api.platform.v1 requirement"));
    } else {
        None
    };
    reject_capability_contract(&contract, &format!("{field_name} contract"))?;
    let mut visibility = text_field_or(declared, "visibility", "public");
    if visibility.is_empty() {
        visibility = "public".into();
    }
    if !INTERFACE_VISIBILITIES.contains(&visibility.as_str()) {
        return refuse(format!(
            "{field_name} has unsupported visibility {}; expected one of {}", repr_text(&visibility), INTERFACE_VISIBILITIES.join(", ")));
    }
    let required = flag(declared, "required", true);
    let is_public = visibility == "public";
    if is_public && !is_known_public_contract(&contract, contracts)? {
        let is_public_kind = contract.starts_with("api.") || contract.starts_with("component.");
        if !(deployed && is_public_kind && (section == "provides" || !required)) {
            return Err(unknown_public_contract(&field_name, &contract));
        }
        visibility = UNRESOLVED_VISIBILITY.into();
    }
    let labels = string_mapping(get(declared, "labels"), &format!("{field_name}.labels"))?;
    let endpoints = endpoint_mapping(get_true(declared, "endpoints"), &format!("{field_name}.endpoints"))?;
    if is_public && !endpoints.is_empty() {
        return refuse(format!(
            "{field_name} declares endpoints on a public interface; \
             public interface endpoints are defined by the referenced R2Kernel spec contract"));
    }
    let cardinality = text_field_or(declared, "cardinality", "one");
    Ok(InterfaceDeclaration { name, contract, visibility, required, cardinality, labels, endpoints, actions })
}

fn endpoint_mapping(value: Option<&Tree>, field_name: &str) -> Result<OrderedMap<String, Vec<String>>> {
    let mut endpoints = OrderedMap::new();
    let Some(value) = value else { return Ok(endpoints) };
    let Some(entries) = python::as_mapping(value) else { return refuse(format!("{field_name} must be a mapping")) };
    for (key, items) in entries {
        let kind = key_text(key);
        if kind.is_empty() {
            return refuse(format!("{field_name} contains an empty endpoint kind"));
        }
        let names = match (python::as_text(items), python::iterate(items)) {
            (Some(name), _) => vec![python::strip(name).to_string()],
            (None, Some(items)) => items.iter().map(stripped).collect(),
            (None, None) => return refuse(format!("{field_name}.{kind} must be a string or list")),
        };
        endpoints.insert(kind, names.into_iter().filter(|name| !name.is_empty()).collect());
    }
    Ok(endpoints)
}

/// The APIs that a compound offers through its requirements.
pub(super) fn parse_export_declarations(
    value: Option<&Tree>,
    role: &str,
    requires: &OrderedMap<String, InterfaceDeclaration>,
    manifest_path: &Path,
    contracts: &Contracts,
) -> Result<OrderedMap<String, ExportDeclaration>> {
    let shown = manifest_path.display();
    let mut exports = OrderedMap::new();
    let Some(value) = value else { return Ok(exports) };
    if role != "compound" {
        return refuse(format!("Only compound subsystems may declare exports: {shown}"));
    }
    let Some(entries) = python::as_mapping(value) else { return refuse(format!("exports must be a mapping: {shown}")) };
    for (key, export) in entries {
        let name = key_text(key);
        let Some(export) = python::as_mapping(export).filter(|_| !name.is_empty()) else {
            return refuse(format!("exports contains an invalid declaration: {shown}"));
        };
        if get(export, "actions").is_some() {
            return refuse(format!("exports.{name}.actions is only valid on an api.platform.v1 requirement"));
        }
        let contract = text_field(export, "contract");
        reject_capability_contract(&contract, &format!("exports.{name} contract"))?;
        if !contract.starts_with("api.") || !is_known_public_contract(&contract, contracts)? {
            return refuse(format!("exports.{name}.contract must reference a known api.* contract: {}", repr_text(&contract)));
        }
        let Some(source) = get_true(export, "from").or_else(|| get(export, "source")).and_then(python::as_mapping) else {
            return refuse(format!("exports.{name}.from must be a mapping"));
        };
        let requirement = text_field(source, "requirement");
        let Some(required) = requires.get(&requirement) else {
            return refuse(format!("exports.{name}.from.requirement references unknown requirement {}", repr_text(&requirement)));
        };
        reject_unresolved(required, &format!("requires.{requirement}"))?;
        if required.visibility != "public" || !required.contract.starts_with("component.") {
            return refuse(format!("exports.{name} must project a public component.* requirement, got {}", required.contract));
        }
        if !contracts.component(&required.contract)?.conformance_apis.contains(&contract) {
            return refuse(format!(
                "exports.{name} selects {contract}, but {} does not guarantee it in conformance_apis", required.contract));
        }
        exports.insert(name.clone(), ExportDeclaration { name, contract, requirement });
    }
    Ok(exports)
}
