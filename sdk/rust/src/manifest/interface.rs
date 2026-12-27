//! API contracts and message sets of the dictionary.
use super::contracts::{Contracts, SpecError};
use super::ordered::OrderedMap;
use super::python::{self, flag, get, get_true, present, text_field, text_field_or, Mapping};
use crate::yaml::Tree;

/// Every public spec document has this version.
const SPEC_DOCUMENT_VERSION: i64 = 1;
const MESSAGE_SET_KIND: &str = "message_set";
const NAMESPACE_DEFAULTS_KIND: &str = "namespace_defaults";
const LEGACY_HEADER_KEYS: [&str; 2] = ["schema_version", "namespace"];
/// The frame policy that ties fields of published messages to spatial ports.
const SPATIAL_PORTS_FRAME_POLICY: &str = "spatial_ports";
/// The types that are not messages, in lower case.
const BUILTIN_TYPES: [&str; 23] = [
    "int32", "uint8", "uint16", "uint32", "int64", "float32", "float64", "double", "bool", "boolean", "string", "str", "bytes",
    "position", "orientation", "pose", "jointvector", "jointeffort", "wrench", "payload", "inertia", "taskforce", "tasktorque",
];

/// What the manifest rules use of an API contract or message set.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct InterfaceSpec {
    pub id: String,
    pub messages: OrderedMap<String, Vec<Field>>,
    pub events: Vec<Event>,
    pub controls: Vec<Endpoint>,
    pub procedures: Vec<Endpoint>,
    pub operations: Vec<Endpoint>,
    /// Message field to spatial port; empty unless the policy is `spatial_ports`.
    pub frame_ports: OrderedMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Field {
    pub name: String,
    pub type_name: String,
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Event {
    pub topic: String,
    pub type_name: String,
    pub direction: String,
}

/// A Control, Procedure or Operation. A Control is named by its topic.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Endpoint {
    pub name: String,
    /// The role of each message, such as `request`, and its type.
    types: Vec<(&'static str, String)>,
}

impl Endpoint {
    /// Whether every message is untyped bytes.
    pub fn is_raw(&self) -> bool {
        self.types.iter().all(|(_, type_name)| type_name == "bytes")
    }
}

/// How a kind of endpoint is written.
struct EndpointKind {
    label: &'static str,
    /// The list of the document that holds them.
    list: &'static str,
    name_key: &'static str,
    /// The message types besides the request.
    replies: &'static [&'static str],
    has_state: bool,
}

const CONTROL: EndpointKind = EndpointKind { label: "control", list: "controls", name_key: "topic", replies: &["response"], has_state: false };
const PROCEDURE: EndpointKind = EndpointKind { label: "procedure", list: "procedures", name_key: "name", replies: &["response"], has_state: false };
const OPERATION: EndpointKind = EndpointKind { label: "operation", list: "operations", name_key: "name", replies: &["feedback", "result"], has_state: true };

impl InterfaceSpec {
    pub fn events(&self, direction: &str) -> Vec<String> {
        self.events.iter().filter(|event| event.direction == direction).map(|event| event.topic.clone()).collect()
    }
}

fn error<T>(message: String) -> Result<T, SpecError> {
    Err(SpecError::Value(message))
}

/// Reads a contract document. `source` names it in errors.
pub(super) fn parse_interface_spec(document: &Mapping, source: &str, contracts: &Contracts) -> Result<InterfaceSpec, SpecError> {
    let id = text_field(document, "id");
    if id.is_empty() {
        return error(format!("Interface spec is missing id: {source}"));
    }
    let legacy = LEGACY_HEADER_KEYS.into_iter().filter(|key| get(document, key).is_some()).collect::<Vec<_>>();
    if !legacy.is_empty() {
        return error(format!("Legacy header key(s) {} in {source}; use version, id, and kind", legacy.join(", ")));
    }
    python::version(document)?;
    let kind = text_field(document, "kind");
    if id.starts_with("msg.") || kind == MESSAGE_SET_KIND {
        if kind != MESSAGE_SET_KIND {
            return error(format!("Message set {id} must declare kind: {MESSAGE_SET_KIND} ({source})"));
        }
        if !python::equals_int(get(document, "version"), SPEC_DOCUMENT_VERSION) {
            return error(format!("Message set {id} must declare version: {SPEC_DOCUMENT_VERSION} ({source})"));
        }
    }
    let imports = parse_imports(present(document, "imports"), source)?;
    let mut messages = parse_messages(get_true(document, "messages"), source)?;

    let events = match get_true(document, "events") {
        None => Vec::new(),
        Some(events) => python::iterate(events).ok_or_else(|| SpecError::not_iterable(events))?
            .iter().map(|event| parse_event(event, source)).collect::<Result<_, _>>()?,
    };
    let mut endpoints = |kind| parse_endpoints(document, kind, source, &mut messages);
    let (controls, procedures, operations) = (endpoints(&CONTROL)?, endpoints(&PROCEDURE)?, endpoints(&OPERATION)?);

    let names = TypeNames { id: &id, messages: &messages, imports: &imports, contracts };
    let mut spec = InterfaceSpec { id: id.clone(), messages: OrderedMap::new(), events, controls, procedures, operations, frame_ports: OrderedMap::new() };
    for (name, fields) in messages.iter() {
        let fields = fields.iter().map(|field| Ok(Field { type_name: names.qualify(&field.type_name)?, ..field.clone() }));
        spec.messages.insert(name.clone(), fields.collect::<Result<_, SpecError>>()?);
    }
    for event in &mut spec.events {
        event.type_name = names.qualify(&event.type_name)?;
    }
    for endpoint in spec.controls.iter_mut().chain(&mut spec.procedures).chain(&mut spec.operations) {
        for (_, type_name) in &mut endpoint.types {
            *type_name = names.qualify(type_name)?;
        }
    }
    check_types(&spec, source)?;
    spec.frame_ports = parse_frame_ports(document, &spec, source, contracts)?;
    for key in ["timing", "state_model", "failure_semantics", "authority", "limits", "conformance"] {
        metadata(present(document, key), key, source)?;
    }
    Ok(spec)
}

/// The versions of namespaces that are written without one.
pub(super) fn parse_namespace_defaults(document: &Mapping, source: &str) -> Result<OrderedMap<String, String>, SpecError> {
    // The file of a package may consist of the namespaces alone.
    if get(document, "version").is_some_and(|version| !python::equals_int(Some(version), SPEC_DOCUMENT_VERSION)) {
        return error(format!("defaults version must be {SPEC_DOCUMENT_VERSION} in {source}"));
    }
    if get(document, "kind").is_some_and(|kind| python::as_text(kind) != Some(NAMESPACE_DEFAULTS_KIND)) {
        return error(format!("defaults kind must be {NAMESPACE_DEFAULTS_KIND} in {source}"));
    }
    let Some(namespaces) = get_true(document, "namespaces") else { return Ok(OrderedMap::new()) };
    let namespaces = python::as_mapping(namespaces)
        .ok_or_else(|| SpecError::Value(format!("defaults namespaces must be a mapping in {source}")))?;
    Ok(namespaces.iter().map(|(namespace, version)| (python::key_text(namespace), true_text(version)))
        .filter(|(namespace, version)| !namespace.is_empty() && !version.is_empty()).collect())
}

/// `str(value or "").strip()`.
fn true_text(value: &Tree) -> String {
    if python::truthy(value) { python::stripped(value) } else { String::new() }
}

fn metadata<'a>(value: Option<&'a Tree>, key: &str, source: &str) -> Result<&'a Mapping, SpecError> {
    match value {
        None => Ok(&[]),
        Some(value) => python::as_mapping(value).ok_or_else(|| SpecError::Value(format!("{key} must be a mapping in {source}"))),
    }
}

fn is_version(text: &str) -> bool {
    text.strip_prefix('v').is_some_and(|number| !number.is_empty() && number.chars().all(|digit| digit.is_ascii_digit()))
}

fn is_versioned_namespace(text: &str) -> bool {
    let mut parts = text.split('.').filter(|part| !part.is_empty()).rev();
    parts.next().is_some_and(is_version) && parts.next().is_some()
}

fn parse_imports(value: Option<&Tree>, source: &str) -> Result<OrderedMap<String, String>, SpecError> {
    let mut imports = OrderedMap::new();
    for (namespace, version) in metadata(value, "imports", source)? {
        let (namespace, version) = (python::key_text(namespace), true_text(version));
        if namespace.is_empty() || version.is_empty() {
            return error(format!("imports entries must be non-empty in {source}"));
        }
        if is_versioned_namespace(&namespace) {
            return error(format!("imports key '{namespace}' must omit the version suffix in {source}"));
        }
        if !is_version(&version) {
            return error(format!("imports version '{version}' must use vN form in {source}"));
        }
        imports.insert(namespace, version);
    }
    Ok(imports)
}

fn parse_messages(value: Option<&Tree>, source: &str) -> Result<OrderedMap<String, Vec<Field>>, SpecError> {
    let mut messages = OrderedMap::new();
    let Some(value) = value else { return Ok(messages) };
    for (key, message) in metadata(Some(value), "messages", source)? {
        let name = python::text_of_value(&key.meaning);
        let message = python::as_mapping(message)
            .ok_or_else(|| SpecError::Value(format!("message '{name}' must be an object in {source}")))?;
        let fields = match get_true(message, "fields") {
            None => Vec::new(),
            Some(Tree::Sequence(fields)) => parse_fields(fields, &format!("message '{name}' field"), source)?,
            Some(_) => return error(format!("message '{name}' fields must be a list in {source}")),
        };
        messages.insert(name, fields);
    }
    Ok(messages)
}

fn parse_fields(fields: &[Tree], subject: &str, source: &str) -> Result<Vec<Field>, SpecError> {
    fields.iter().map(|field| {
        let field = python::as_mapping(field)
            .ok_or_else(|| SpecError::Value(format!("{subject} must be an object in {source}")))?;
        let (name, type_name) = (text_field(field, "name"), text_field(field, "type"));
        if name.is_empty() || type_name.is_empty() {
            return error(format!("{subject} is missing name/type in {source}"));
        }
        Ok(Field { name, type_name, optional: flag(field, "optional", false) })
    }).collect()
}

fn parse_event(event: &Tree, source: &str) -> Result<Event, SpecError> {
    let event = python::as_mapping(event).ok_or_else(|| SpecError::Value(format!("event spec must be an object in {source}")))?;
    let (topic, type_name) = (text_field(event, "topic"), text_field(event, "type"));
    let direction = text_field_or(event, "direction", "publish");
    if !matches!(direction.as_str(), "publish" | "subscribe") {
        return error(format!("event '{topic}' has invalid direction '{direction}' in {source}"));
    }
    if topic.is_empty() || type_name.is_empty() {
        return error(format!("event spec is missing topic/type in {source}"));
    }
    metadata(present(event, "semantics"), "event semantics", source)?;
    Ok(Event { topic, type_name, direction })
}

fn parse_endpoints(
    document: &Mapping,
    kind: &EndpointKind,
    source: &str,
    messages: &mut OrderedMap<String, Vec<Field>>,
) -> Result<Vec<Endpoint>, SpecError> {
    match get_true(document, kind.list) {
        None => Ok(Vec::new()),
        Some(Tree::Sequence(endpoints)) => endpoints.iter().map(|endpoint| parse_endpoint(endpoint, kind, source, messages)).collect(),
        Some(_) => error(format!("{} must be a list in {source}", kind.list)),
    }
}

fn parse_endpoint(
    endpoint: &Tree,
    kind: &EndpointKind,
    source: &str,
    messages: &mut OrderedMap<String, Vec<Field>>,
) -> Result<Endpoint, SpecError> {
    let label = kind.label;
    let endpoint = python::as_mapping(endpoint).ok_or_else(|| SpecError::Value(format!("{label} spec must be an object in {source}")))?;
    let (name, mut request) = (text_field(endpoint, kind.name_key), text_field(endpoint, "request"));
    let arguments = match present(endpoint, "args") {
        None => Vec::new(),
        Some(Tree::Sequence(arguments)) => parse_fields(arguments, "endpoint arg", source)?,
        Some(_) => return error(format!("args must be a list in {source}")),
    };
    let replies = kind.replies.iter().map(|reply| (*reply, text_field(endpoint, reply))).collect::<Vec<_>>();
    let timing = text_field_or(endpoint, "timing_support", "none");
    if !matches!(timing.as_str(), "" | "none" | "optional" | "required") {
        return error(format!("timing_support must be one of none|optional|required in {source}"));
    }
    if name.is_empty() || replies.iter().any(|(_, type_name)| type_name.is_empty()) {
        return error(format!("{label} spec is missing {}/{} in {source}", kind.name_key, kind.replies.join("/")));
    }
    match (request.is_empty(), arguments.is_empty()) {
        (false, false) => return error(format!("{label} '{name}' cannot declare both request and args in {source}")),
        (true, true) => return error(format!("{label} '{name}' must declare request or args in {source}")),
        (true, false) => {
            request = generated_message_name(&name, messages);
            messages.insert(request.clone(), arguments);
        }
        (false, true) => {}
    }
    metadata(present(endpoint, "semantics"), &format!("{label} semantics"), source)?;
    let state = present(endpoint, "state").filter(|_| kind.has_state).map(python::stripped).filter(|state| !state.is_empty());
    let types = std::iter::once(("request", request)).chain(replies).chain(state.map(|state| ("state", state)));
    Ok(Endpoint { name, types: types.collect() })
}

/// The name of the message made from the `args` of an endpoint.
fn generated_message_name(endpoint: &str, messages: &OrderedMap<String, Vec<Field>>) -> String {
    let words = endpoint.split(|character: char| !character.is_alphanumeric()).filter(|word| !word.is_empty());
    let name = words.map(|word| {
        let mut rest = word.chars();
        rest.next().into_iter().flat_map(char::to_uppercase).chain(rest).collect::<String>()
    }).collect::<String>();
    let name = format!("{}Args", if name.is_empty() { "Endpoint" } else { &name });
    if !messages.contains_key(&name) {
        return name;
    }
    let mut index = 2;
    while messages.contains_key(&format!("{name}{index}")) {
        index += 1;
    }
    format!("{name}{index}")
}

/// The scope in which a document writes its type names.
struct TypeNames<'a> {
    id: &'a str,
    messages: &'a OrderedMap<String, Vec<Field>>,
    imports: &'a OrderedMap<String, String>,
    contracts: &'a Contracts<'a>,
}

impl TypeNames<'_> {
    /// The type with the full, versioned name of its message.
    fn qualify(&self, type_name: &str) -> Result<String, SpecError> {
        // The parts around the element type, collected from the outside in.
        let (mut before, mut after) = (String::new(), Vec::new());
        let mut element = python::strip(type_name);
        loop {
            if let Some(inner) = element.strip_suffix("_array") {
                after.push("_array".to_string());
                element = python::strip(inner);
            } else if let Some(inner) = generic(element, "vector<") {
                before.push_str("vector<");
                after.push(">".into());
                element = python::strip(inner);
            } else if let Some((inner, length)) = generic(element, "array<").and_then(|inner| inner.rsplit_once(',')) {
                before.push_str("array<");
                after.push(format!(", {}>", python::strip(length)));
                element = python::strip(inner);
            } else {
                break;
            }
        }
        after.reverse();
        Ok(format!("{before}{}{}", self.qualify_element(element)?, after.concat()))
    }

    fn qualify_element(&self, name: &str) -> Result<String, SpecError> {
        // An array without a length is reported later.
        if name.is_empty() || generic(name, "array<").is_some() {
            return Ok(name.into());
        }
        let Some((namespace, message)) = name.split_once('/') else {
            return Ok(if self.messages.contains_key(name) { format!("{}/{name}", self.id) } else { name.into() });
        };
        if is_versioned_namespace(namespace) || namespace == self.id {
            return Ok(name.into());
        }
        let version = match self.imports.get(namespace) {
            Some(version) => Some(version.clone()),
            None => self.contracts.namespace_defaults()?.get(namespace).cloned(),
        };
        Ok(version.map_or_else(|| name.into(), |version| format!("{namespace}.{version}/{message}")))
    }
}

/// The text between `<prefix>` and the closing `>`.
fn generic<'a>(type_name: &'a str, prefix: &str) -> Option<&'a str> {
    type_name.strip_prefix(prefix)?.strip_suffix('>')
}

fn check_types(spec: &InterfaceSpec, source: &str) -> Result<(), SpecError> {
    for (message, fields) in spec.messages.iter() {
        for field in fields {
            check_type(spec, &field.type_name, &format!("message {message}.{}", field.name), source)?;
        }
    }
    for event in &spec.events {
        check_type(spec, &event.type_name, &format!("event {}", event.topic), source)?;
    }
    for (kind, endpoints) in [(CONTROL, &spec.controls), (PROCEDURE, &spec.procedures), (OPERATION, &spec.operations)] {
        for endpoint in endpoints {
            for (role, type_name) in &endpoint.types {
                check_type(spec, type_name, &format!("{} {} {role}", kind.label, endpoint.name), source)?;
            }
        }
    }
    Ok(())
}

fn check_type(spec: &InterfaceSpec, type_name: &str, location: &str, source: &str) -> Result<(), SpecError> {
    let mut element = type_name;
    loop {
        if element.is_empty() {
            return error(format!("Empty type reference in {location} ({source})"));
        }
        if let Some(inner) = element.strip_suffix("_array") {
            element = inner;
        } else if let Some(inner) = generic(element, "vector<") {
            element = python::strip(inner);
        } else if let Some(inner) = generic(element, "array<") {
            let is_length = |length: &str| length.chars().all(|digit| digit.is_ascii_digit()) && length.contains(|digit| digit != '0');
            element = match inner.rsplit_once(',').map(|(inner, length)| (python::strip(inner), python::strip(length))) {
                Some((inner, length)) if !inner.is_empty() && is_length(length) => inner,
                _ => return error(format!("Invalid array type '{element}' in {location} ({source})")),
            };
        } else {
            break;
        }
    }
    let known = spec.messages.contains_key(element) || element.split_once('/').is_some_and(|(namespace, message)| {
        namespace == spec.id && spec.messages.contains_key(message) || is_versioned_namespace(namespace) && !message.is_empty()
    });
    let lower = element.to_lowercase();
    if known || BUILTIN_TYPES.contains(&lower.as_str()) || lower.ends_with("_array") {
        return Ok(());
    }
    error(format!("Unknown type '{element}' in {location} of {} ({source})", spec.id))
}

/// The `frames.ports` of the policy `spatial_ports`. Every sample an API with
/// this policy publishes carries, in each of these fields, the frame of that
/// spatial port of its provider. Other policies are only documentation.
fn parse_frame_ports(document: &Mapping, spec: &InterfaceSpec, source: &str, contracts: &Contracts) -> Result<OrderedMap<String, String>, SpecError> {
    let frames = metadata(present(document, "frames"), "frames", source)?;
    let mut ports = OrderedMap::new();
    if get(frames, "policy").and_then(python::as_text) != Some(SPATIAL_PORTS_FRAME_POLICY) {
        return Ok(ports);
    }
    let Some(declared) = get(frames, "ports").and_then(python::as_mapping).filter(|ports| !ports.is_empty()) else {
        return error(format!("frames.policy spatial_ports requires a non-empty frames.ports mapping in {source}"));
    };
    for (field, port) in declared {
        let field = field.meaning.as_str().map(python::strip).unwrap_or_default();
        let port = python::as_text(port).map(python::strip).unwrap_or_default();
        if field.is_empty() || port.is_empty() {
            return error(format!("frames.ports must map message field names to spatial port names in {source}"));
        }
        ports.insert(field.to_string(), port.to_string());
    }
    let published = spec.events.iter().filter(|event| event.direction == "publish").collect::<Vec<_>>();
    if published.is_empty() {
        return error(format!("frames.policy spatial_ports requires a published event in {source}"));
    }
    for event in published {
        let Some(fields) = published_message(spec, &event.type_name, contracts)? else {
            return error(format!(
                "frames.ports cannot be checked: message {} of event '{}' is not found in {source}", event.type_name, event.topic));
        };
        for name in ports.keys() {
            // Of two fields with one name the last counts.
            let field = fields.iter().rfind(|field| field.name == *name);
            if !field.is_some_and(|field| !field.optional && matches!(field.type_name.as_str(), "string" | "str")) {
                return error(format!(
                    "frames.ports field '{name}' must be a required string field of {} (event '{}') in {source}", event.type_name, event.topic));
            }
        }
    }
    Ok(ports)
}

fn published_message(spec: &InterfaceSpec, type_name: &str, contracts: &Contracts) -> Result<Option<Vec<Field>>, SpecError> {
    let Some((namespace, message)) = type_name.split_once('/') else { return Ok(spec.messages.get(type_name).cloned()) };
    if namespace == spec.id {
        return Ok(spec.messages.get(message).cloned());
    }
    let set = contracts.published_message_set(namespace)?;
    Ok(set.filter(|set| set.id == namespace).and_then(|set| set.messages.get(message).cloned()))
}
