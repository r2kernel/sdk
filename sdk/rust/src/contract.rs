//! API contracts and components of the message dictionary.
//!
//! The installed runtime library supplies the files, so the SDK carries no copy
//! of the standard dictionary and vendor files are found by the same rules.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

use crate::library::{LibraryError, LibraryResult};
use crate::prepared_codec::PreparedSchemaContext;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventEndpointSpec {
    pub topic: String,
    pub type_name: String,
    pub direction: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcedureEndpointSpec {
    pub name: String,
    pub request: String,
    pub response: String,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlEndpointSpec {
    pub topic: String,
    pub request: String,
    pub response: String,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationEndpointSpec {
    pub name: String,
    pub request: String,
    pub feedback: String,
    pub result: String,
    pub state: Option<String>,
    pub timing_support: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiContractSpec {
    pub id: String,
    pub name: String,
    pub version: u32,
    pub description: String,
    pub events: Vec<EventEndpointSpec>,
    pub controls: Vec<ControlEndpointSpec>,
    pub procedures: Vec<ProcedureEndpointSpec>,
    pub operations: Vec<OperationEndpointSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSpec {
    pub id: String,
    pub name: String,
    pub version: u32,
    pub description: String,
    pub conformance_apis: Vec<String>,
    pub spatial: SpatialConformance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpatialConformance {
    pub participation: String,
    pub ports: BTreeMap<String, SpatialPortSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpatialPortSpec {
    pub direction: String,
    pub semantic: String,
    pub required: bool,
}

#[derive(Debug, Deserialize)]
struct RawApiContractDoc {
    id: String,
    name: Option<String>,
    version: Option<u32>,
    description: Option<String>,
    imports: Option<BTreeMap<String, String>>,
    messages: Option<BTreeMap<String, Value>>,
    events: Option<Vec<RawEventEndpoint>>,
    controls: Option<Vec<RawControlEndpoint>>,
    procedures: Option<Vec<RawProcedureEndpoint>>,
    operations: Option<Vec<RawOperationEndpoint>>,
}

#[derive(Debug, Deserialize)]
struct RawEventEndpoint {
    topic: String,
    #[serde(rename = "type")]
    type_name: String,
    direction: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawControlEndpoint {
    topic: String,
    request: Option<String>,
    args: Option<Vec<RawArgField>>,
    response: String,
    timing_support: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawProcedureEndpoint {
    name: String,
    request: Option<String>,
    args: Option<Vec<RawArgField>>,
    response: String,
    timing_support: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawOperationEndpoint {
    name: String,
    request: Option<String>,
    args: Option<Vec<RawArgField>>,
    feedback: String,
    result: String,
    state: Option<String>,
    timing_support: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawArgField {
    name: String,
    #[serde(rename = "type")]
    type_name: String,
}

#[derive(Debug, Deserialize)]
struct RawComponentDoc {
    id: String,
    name: Option<String>,
    version: Option<u32>,
    description: Option<String>,
    conformance_apis: Vec<String>,
    spatial: RawSpatialConformance,
}

#[derive(Debug, Deserialize)]
struct RawSpatialConformance {
    participation: String,
    #[serde(default)]
    ports: BTreeMap<String, RawSpatialPort>,
}

#[derive(Debug, Deserialize)]
struct RawSpatialPort {
    direction: String,
    semantic: String,
    #[serde(default = "default_true")]
    required: bool,
}

fn document<T: serde::de::DeserializeOwned>(text: &str) -> LibraryResult<T> {
    let value = crate::yaml::value(text).map_err(|_| LibraryError::InvalidArgument)?;
    serde_json::from_value(value).map_err(|_| LibraryError::InvalidArgument)
}

fn default_true() -> bool {
    true
}

/// Load and qualify the API from the same immutable source snapshot as codecs.
pub fn load_api_contract_spec(
    id: &str,
    context: &PreparedSchemaContext,
) -> LibraryResult<ApiContractSpec> {
    let path = spec_relative_path("apis", id)?;
    let raw = context.spec_text(&path.to_string_lossy())?;
    let doc: RawApiContractDoc = document(&raw)?;
    let defaults: Value = document(&context.spec_text("defaults.yaml")?)?;
    let versions = defaults
        .get("namespaces")
        .ok_or(LibraryError::InvalidArgument)?;
    let imports = doc.imports.unwrap_or_default();
    let local = doc.messages.unwrap_or_default();
    let qualify = |reference: &str| -> LibraryResult<String> {
        let reference = reference.trim();
        if let Some((namespace, name)) = reference.split_once('/') {
            if namespace
                .rsplit('.')
                .next()
                .map(|part| {
                    part.starts_with('v')
                        && part.len() > 1
                        && part[1..].chars().all(|c| c.is_ascii_digit())
                })
                .unwrap_or(false)
            {
                return Ok(reference.into());
            }
            let version = imports
                .get(namespace)
                .map(String::as_str)
                .or_else(|| versions.get(namespace).and_then(Value::as_str))
                .ok_or(LibraryError::InvalidArgument)?;
            return Ok(format!("{namespace}.{version}/{name}"));
        }
        if local.contains_key(reference) {
            return Ok(format!("{id}/{reference}"));
        }
        Ok(reference.into())
    };
    let mut spec = parse_api_contract_spec(&raw)?;
    if spec.id != id {
        return Err(LibraryError::InvalidArgument);
    }
    for event in &mut spec.events {
        event.type_name = qualify(&event.type_name)?;
    }
    for control in &mut spec.controls {
        control.request = qualify(&control.request)?;
        control.response = qualify(&control.response)?;
    }
    for procedure in &mut spec.procedures {
        procedure.request = qualify(&procedure.request)?;
        procedure.response = qualify(&procedure.response)?;
    }
    for operation in &mut spec.operations {
        operation.request = qualify(&operation.request)?;
        operation.feedback = qualify(&operation.feedback)?;
        operation.result = qualify(&operation.result)?;
        if let Some(state) = &mut operation.state {
            *state = qualify(state)?;
        }
    }
    Ok(spec)
}
pub fn load_component_spec(
    id: &str,
    context: &PreparedSchemaContext,
) -> LibraryResult<ComponentSpec> {
    let path = spec_relative_path("components", id)?;
    let spec = parse_component_spec(&context.spec_text(&path.to_string_lossy())?)?;
    if spec.id != id {
        return Err(LibraryError::InvalidArgument);
    }
    Ok(spec)
}
pub fn expand_declared_api_ids(
    apis: &[String],
    components: &[String],
    context: &PreparedSchemaContext,
) -> LibraryResult<Vec<String>> {
    let mut result = apis.to_vec();
    for component in components {
        for api in load_component_spec(component, context)?.conformance_apis {
            if !result.contains(&api) {
                result.push(api);
            }
        }
    }
    Ok(result)
}

fn parse_api_contract_spec(raw: &str) -> LibraryResult<ApiContractSpec> {
    let doc: RawApiContractDoc = document(raw)?;
    let mut generated_names = doc
        .messages
        .as_ref()
        .map(|messages| messages.keys().cloned().collect())
        .unwrap_or_default();
    let id = doc.id.trim().to_string();
    if id.is_empty() {
        return Err(LibraryError::InvalidArgument);
    }
    Ok(ApiContractSpec {
        id: id.clone(),
        name: doc.name.unwrap_or_else(|| id.clone()),
        version: doc.version.unwrap_or(1),
        description: doc.description.unwrap_or_default(),
        events: doc
            .events
            .unwrap_or_default()
            .into_iter()
            .map(|event| EventEndpointSpec {
                topic: event.topic,
                type_name: event.type_name,
                direction: event.direction.unwrap_or_else(|| "publish".to_string()),
            })
            .collect(),
        controls: doc
            .controls
            .unwrap_or_default()
            .into_iter()
            .map(|endpoint| ControlEndpointSpec {
                topic: endpoint.topic.clone(),
                request: resolve_request_type(
                    &id,
                    &endpoint.topic,
                    endpoint.request,
                    endpoint.args,
                    &mut generated_names,
                ),
                response: endpoint.response,
                timing_support: endpoint
                    .timing_support
                    .unwrap_or_else(|| "none".to_string()),
            })
            .collect(),
        procedures: doc
            .procedures
            .unwrap_or_default()
            .into_iter()
            .map(|endpoint| ProcedureEndpointSpec {
                name: endpoint.name.clone(),
                request: resolve_request_type(
                    &id,
                    &endpoint.name,
                    endpoint.request,
                    endpoint.args,
                    &mut generated_names,
                ),
                response: endpoint.response,
                timing_support: endpoint
                    .timing_support
                    .unwrap_or_else(|| "none".to_string()),
            })
            .collect(),
        operations: doc
            .operations
            .unwrap_or_default()
            .into_iter()
            .map(|endpoint| OperationEndpointSpec {
                name: endpoint.name.clone(),
                request: resolve_request_type(
                    &id,
                    &endpoint.name,
                    endpoint.request,
                    endpoint.args,
                    &mut generated_names,
                ),
                feedback: endpoint.feedback,
                result: endpoint.result,
                state: endpoint.state,
                timing_support: endpoint
                    .timing_support
                    .unwrap_or_else(|| "none".to_string()),
            })
            .collect(),
    })
}

fn spec_relative_path(top_level: &str, spec_id: &str) -> LibraryResult<PathBuf> {
    let parts: Vec<&str> = spec_id.split('.').filter(|part| !part.is_empty()).collect();
    if parts.len() < 2 {
        return Err(LibraryError::InvalidArgument);
    }
    let version = parts
        .last()
        .copied()
        .ok_or(LibraryError::InvalidArgument)?;
    let namespace_parts = &parts[..parts.len() - 1];
    let mut path = PathBuf::from(top_level);
    for part in namespace_parts {
        path.push(part);
    }
    path.push(format!("{version}.yaml"));
    Ok(path)
}

fn parse_component_spec(raw: &str) -> LibraryResult<ComponentSpec> {
    let doc: RawComponentDoc = document(raw)?;
    let id = doc.id.trim().to_string();
    if id.is_empty() {
        return Err(LibraryError::InvalidArgument);
    }
    let participation = doc.spatial.participation.trim().to_string();
    if !matches!(participation.as_str(), "none" | "required") {
        return Err(LibraryError::InvalidArgument);
    }
    if participation == "none" && !doc.spatial.ports.is_empty() {
        return Err(LibraryError::InvalidArgument);
    }
    if participation == "required" && doc.spatial.ports.is_empty() {
        return Err(LibraryError::InvalidArgument);
    }
    let mut ports = BTreeMap::new();
    for (name, port) in doc.spatial.ports {
        if name.trim().is_empty()
            || !matches!(port.direction.as_str(), "import" | "export")
            || port.semantic.trim().is_empty()
        {
            return Err(LibraryError::InvalidArgument);
        }
        ports.insert(
            name,
            SpatialPortSpec {
                direction: port.direction,
                semantic: port.semantic,
                required: port.required,
            },
        );
    }
    Ok(ComponentSpec {
        id: id.clone(),
        name: doc.name.unwrap_or_else(|| id.clone()),
        version: doc.version.unwrap_or(1),
        description: doc.description.unwrap_or_default(),
        conformance_apis: doc.conformance_apis,
        spatial: SpatialConformance {
            participation,
            ports,
        },
    })
}

fn resolve_request_type(
    owner_id: &str,
    endpoint_name: &str,
    request: Option<String>,
    args: Option<Vec<RawArgField>>,
    generated_names: &mut BTreeSet<String>,
) -> String {
    if let Some(request) = request {
        return request;
    }
    if let Some(args) = args {
        if args.is_empty() {
            return format!("{owner_id}/{}Args", to_pascal_case(endpoint_name));
        }
        let _field_count = args
            .iter()
            .filter(|field| !field.name.trim().is_empty() && !field.type_name.trim().is_empty())
            .count();
        let base = format!("{}Args", to_pascal_case(endpoint_name));
        let generated = allocate_generated_name(&base, generated_names);
        return format!("{owner_id}/{generated}");
    }
    String::new()
}

fn to_pascal_case(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect();
    let mut out = String::new();
    for part in cleaned.split_whitespace() {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        "Endpoint".to_string()
    } else {
        out
    }
}

fn allocate_generated_name(base: &str, generated_names: &mut BTreeSet<String>) -> String {
    if generated_names.insert(base.to_string()) {
        return base.to_string();
    }
    let mut index = 2usize;
    loop {
        let candidate = format!("{base}{index}");
        if generated_names.insert(candidate.clone()) {
            return candidate;
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn standard() -> PreparedSchemaContext {
        PreparedSchemaContext::new(Some(vec![])).unwrap()
    }

    #[test]
    fn the_library_supplies_every_standard_contract_and_component() {
        let (context, spec) = (standard(), std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec"));
        let mut loaded = 0;
        for top in ["apis", "components"] {
            let mut pending = vec![spec.join(top)];
            while let Some(directory) = pending.pop() {
                for entry in std::fs::read_dir(&directory).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        pending.push(path);
                    } else if path.extension().is_some_and(|value| value == "yaml") {
                        let id = path.strip_prefix(spec.join(top)).unwrap().with_extension("").to_string_lossy().replace('/', ".");
                        match top {
                            "apis" => assert_eq!(load_api_contract_spec(&id, &context).unwrap().id, id),
                            _ => assert_eq!(load_component_spec(&id, &context).unwrap().id, id),
                        }
                        loaded += 1;
                    }
                }
            }
        }
        assert!(loaded > 60, "only {loaded} files were found");
        assert!(load_api_contract_spec("api.capability.mobility.body_motion.v1", &context).is_err());
    }

    #[test]
    fn contracts_name_their_endpoints_and_types() {
        let context = standard();
        let timed = load_api_contract_spec("api.io.digital.timed_output.v1", &context).unwrap();
        assert_eq!(timed.controls.len(), 1);
        assert_eq!(timed.controls[0].topic, "digital_output_control");
        assert_eq!(timed.controls[0].request, "msg.io.digital.timed_output.v1/TimedOutputControlRequest");
        assert_eq!(timed.controls[0].timing_support, "required");
        let gripper = load_component_spec("component.gripper.v1", &context).unwrap();
        assert_eq!((gripper.spatial.participation.as_str(), gripper.spatial.ports["base"].direction.as_str()), ("required", "import"));
        assert_eq!(expand_declared_api_ids(&[], &[gripper.id], &context).unwrap(), ["api.end_effector.gripper.v1"]);
    }

    #[test]
    fn a_contract_id_becomes_a_path() {
        assert_eq!(spec_relative_path("apis", "api.motion.manipulator.cartesian.v1").unwrap(),
            PathBuf::from("apis/api/motion/manipulator/cartesian/v1.yaml"));
        assert!(spec_relative_path("apis", "v1").is_err());
    }
}
