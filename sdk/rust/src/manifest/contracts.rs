//! The contracts of the dictionary: how a document is found and read.
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;


use super::interface::{parse_interface_spec, parse_namespace_defaults, InterfaceSpec};
use super::library::SpecLibrary;
use super::model::ManifestError;
use super::ordered::OrderedMap;
use super::paths::{os_error, resolve};
use super::python::{self, flag, get_true, present, repr_text, text_field, Mapping};
use crate::yaml::{self, Key, Tree};

const CAPABILITY_CONTRACT_PREFIX: &str = "capability.";

/// Why a contract cannot be used. The rules treat the kinds differently: a
/// contract that does not exist may be reported elsewhere, a broken one not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SpecError {
    /// The contract is missing or breaks a rule of contracts.
    Contract(String),
    /// A document that is asked for by its ID does not exist.
    Missing(String),
    /// A document cannot be read or has an invalid value.
    Value(String),
    /// A document is not YAML, or a value has an impossible type.
    Other(String),
    /// The runtime library, and with it the standard dictionary, is missing.
    /// No rule may take that for a missing contract.
    Unavailable(String),
}

impl SpecError {
    pub fn not_iterable(value: &Tree) -> Self {
        Self::Other(format!("'{}' object is not iterable", python::type_name(value)))
    }
}

impl fmt::Display for SpecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Contract(message) | Self::Missing(message) | Self::Value(message) | Self::Other(message) | Self::Unavailable(message)) = self;
        formatter.write_str(message)
    }
}

impl From<SpecError> for ManifestError {
    fn from(error: SpecError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<ManifestError> for SpecError {
    fn from(error: ManifestError) -> Self {
        Self::Other(error.message().into())
    }
}

type SpecResult<T> = Result<T, SpecError>;

/// A component: the APIs it guarantees and the spatial ports it needs.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ComponentSpec {
    pub id: String,
    pub conformance_apis: Vec<String>,
    pub spatial_required: bool,
    pub ports: OrderedMap<String, SpatialPortSpec>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct SpatialPortSpec {
    pub direction: String,
    pub required: bool,
}

/// A document of the dictionary and the name errors give it.
pub(super) struct SpecDocument {
    pub text: String,
    pub source: PathBuf,
}

/// The contracts seen from one set of spec roots, each read once.
pub(super) struct Contracts<'a> {
    library: &'a dyn SpecLibrary,
    roots: Vec<PathBuf>,
    interfaces: RefCell<HashMap<String, SpecResult<Rc<InterfaceSpec>>>>,
    components: RefCell<HashMap<String, SpecResult<Rc<ComponentSpec>>>>,
    defaults: OnceCell<SpecResult<OrderedMap<String, String>>>,
}

impl<'a> Contracts<'a> {
    pub fn new(library: &'a dyn SpecLibrary, roots: Vec<PathBuf>) -> Self {
        Self { library, roots, interfaces: RefCell::default(), components: RefCell::default(), defaults: OnceCell::new() }
    }

    /// The first document with this path below the roots, else the one of the
    /// standard dictionary in the runtime library.
    pub fn find(&self, relative: &Path) -> SpecResult<Option<SpecDocument>> {
        if let Some(source) = self.roots.iter().map(|root| root.join(relative)).find(|path| path.exists()) {
            return read_document(source).map(Some);
        }
        let Some(name) = relative.to_str() else { return Ok(None) };
        let text = self.library.standard_text(name).map_err(SpecError::Unavailable)?;
        Ok(text.map(|text| SpecDocument { text, source: relative.into() }))
    }

    pub fn api(&self, id: &str) -> SpecResult<Rc<InterfaceSpec>> {
        cached(&self.interfaces, id, || self.load_api(id))
    }

    pub fn component(&self, id: &str) -> SpecResult<Rc<ComponentSpec>> {
        cached(&self.components, id, || self.load_component(id))
    }

    /// The message set `namespace`, or `None` if there is no such document.
    pub fn message_set(&self, namespace: &str) -> SpecResult<Option<InterfaceSpec>> {
        let relative = relative_spec_path("messages", namespace).map_err(SpecError::Value)?;
        self.find(&relative)?.map(|document| self.parse_interface(document)).transpose()
    }

    /// The message set of a published message. Without a usable document the
    /// message is reported as not found.
    pub fn published_message_set(&self, namespace: &str) -> SpecResult<Option<InterfaceSpec>> {
        let Ok(relative) = relative_spec_path("messages", namespace) else { return Ok(None) };
        let Some(document) = self.find(&relative)? else { return Ok(None) };
        let source = document.source.display().to_string();
        match document.tree()? {
            Tree::Mapping(entries) => parse_interface_spec(&entries, &source, self).map(Some),
            other if python::truthy(&other) => Ok(None),
            _ => parse_interface_spec(&[], &source, self).map(Some),
        }
    }

    pub fn namespace_defaults(&self) -> SpecResult<&OrderedMap<String, String>> {
        self.defaults.get_or_init(|| {
            let Some(document) = self.find(Path::new("defaults.yaml"))? else { return Ok(OrderedMap::new()) };
            let source = document.source.display().to_string();
            let entries = document.mapping()?
                .ok_or_else(|| SpecError::Value(format!("defaults must be a mapping in {source}")))?;
            parse_namespace_defaults(&entries, &source)
        }).as_ref().map_err(Clone::clone)
    }

    fn load_api(&self, id: &str) -> SpecResult<InterfaceSpec> {
        if id.starts_with(CAPABILITY_CONTRACT_PREFIX) {
            return Err(SpecError::Contract(capability_contract_error(id, "contract")));
        }
        let relative = relative_spec_path("apis", id);
        if let Ok(relative) = &relative {
            if let Some(document) = self.find(relative)? {
                return self.parse_interface(document);
            }
        }
        if id.starts_with("api.") {
            let missing = |_| format!("Spec not found for id: {id}");
            return Err(SpecError::Contract(relative.map_or_else(|error| error, missing)));
        }
        // A component may also name the ID or the file of an older interface.
        if let Ok(relative) = relative_spec_path("interfaces", id) {
            if let Some(document) = self.find(&relative)? {
                return self.parse_interface(document);
            }
        }
        let path = Path::new(id);
        if !path.extension().is_some_and(|extension| extension == "yaml" || extension == "yml") {
            return Err(SpecError::Value(format!("Unknown interface spec reference: {id}")));
        }
        let path = resolve(path)?;
        if !path.exists() {
            return Err(SpecError::Value(format!("Interface spec file not found: {}", path.display())));
        }
        self.parse_interface(read_document(path)?)
    }

    fn parse_interface(&self, document: SpecDocument) -> SpecResult<InterfaceSpec> {
        let is_relative_file = !document.source.is_absolute() && document.source.exists();
        let source = if is_relative_file { resolve(&document.source)? } else { document.source.clone() }.display().to_string();
        let entries = document.mapping()?
            .ok_or_else(|| SpecError::Value(format!("Interface spec must be a mapping: {source}")))?;
        parse_interface_spec(&entries, &source, self)
    }

    fn load_component(&self, id: &str) -> SpecResult<ComponentSpec> {
        if id.starts_with(CAPABILITY_CONTRACT_PREFIX) {
            return Err(SpecError::Contract(capability_contract_error(id, "contract")));
        }
        let relative = relative_spec_path("components", id).map_err(SpecError::Contract)?;
        let document = self.find(&relative)?.ok_or_else(|| SpecError::Contract(format!("Spec not found for id: {id}")))?;
        let source = document.source.display().to_string();
        let entries = document.mapping()?
            .ok_or_else(|| SpecError::Contract(format!("Component spec must be a mapping: {source}")))?;
        parse_component(&entries, &source)
    }
}

impl SpecDocument {
    fn tree(&self) -> SpecResult<Tree> {
        match yaml::tree(&self.text) {
            Ok((tree, _)) => Ok(tree),
            Err(error) => Err(SpecError::Other(format!("{} is not valid YAML: {error}", self.source.display()))),
        }
    }

    /// The top mapping. An empty document is an empty mapping.
    fn mapping(&self) -> SpecResult<Option<Vec<(Key, Tree)>>> {
        Ok(match self.tree()? {
            Tree::Mapping(entries) => Some(entries),
            other if python::truthy(&other) => None,
            _ => Some(Vec::new()),
        })
    }
}

fn cached<T>(cache: &RefCell<HashMap<String, SpecResult<Rc<T>>>>, id: &str, load: impl FnOnce() -> SpecResult<T>) -> SpecResult<Rc<T>> {
    if let Some(known) = cache.borrow().get(id) {
        return known.clone();
    }
    let loaded = load().map(Rc::new);
    cache.borrow_mut().insert(id.into(), loaded.clone());
    loaded
}

fn read_document(source: PathBuf) -> SpecResult<SpecDocument> {
    match std::fs::read_to_string(&source) {
        Ok(text) => Ok(SpecDocument { text, source }),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(SpecError::Value(format!("{} is not valid UTF-8 text", source.display()))),
        Err(error) => Err(SpecError::Value(os_error(&error, &source))),
    }
}

/// The path of a document below a spec root: `api.motion.v1` below `apis` is
/// `apis/api/motion/v1.yaml`.
pub(super) fn relative_spec_path(tree: &str, id: &str) -> Result<PathBuf, String> {
    let parts = id.split('.').filter(|part| !part.is_empty()).collect::<Vec<_>>();
    match parts.split_last() {
        Some((version, namespace)) if !namespace.is_empty() => {
            let mut path = PathBuf::from(tree);
            path.extend(namespace);
            path.push(format!("{version}.yaml"));
            Ok(path)
        }
        _ => Err(format!("Invalid spec id: {id}")),
    }
}

/// Capability contracts were removed for 1.0. This says so instead of reporting
/// a missing contract.
fn capability_contract_error(contract: &str, context: &str) -> String {
    format!("{context} {} is not supported; capability contracts were removed, declare an api.* or component.* contract", repr_text(contract))
}

pub(super) fn reject_capability_contract(contract: &str, context: &str) -> Result<(), ManifestError> {
    if contract.starts_with(CAPABILITY_CONTRACT_PREFIX) {
        return Err(ManifestError::new(capability_contract_error(contract, context)));
    }
    Ok(())
}

fn parse_component(document: &Mapping, source: &str) -> SpecResult<ComponentSpec> {
    let refuse = |message: String| Err(SpecError::Contract(message));
    let id = text_field(document, "id");
    if id.is_empty() {
        return refuse(format!("Component spec is missing id: {source}"));
    }
    let conformance_apis = match get_true(document, "conformance_apis") {
        None => Vec::new(),
        Some(apis) => python::iterate(apis).ok_or_else(|| SpecError::not_iterable(apis))?
            .iter().map(python::stripped).filter(|api| !api.is_empty()).collect(),
    };
    if conformance_apis.is_empty() {
        return refuse(format!("Component spec must define conformance_apis: {source}"));
    }
    let Some(spatial) = present(document, "spatial") else {
        return refuse(format!("Component spec {id} must explicitly define spatial.participation: {source}"));
    };
    let Some(spatial) = python::as_mapping(spatial) else {
        return refuse(format!("Component spec {id} spatial must be a mapping: {source}"));
    };
    let participation = text_field(spatial, "participation");
    if !matches!(participation.as_str(), "none" | "required") {
        return refuse(format!("Component spec {id} spatial.participation must be 'none' or 'required'"));
    }
    let ports = parse_component_ports(get_true(spatial, "ports"), &id)?;
    let spatial_required = participation == "required";
    if !spatial_required && !ports.is_empty() {
        return refuse(format!("Component spec {id} cannot declare ports with spatial.participation none"));
    }
    if spatial_required && ports.is_empty() {
        return refuse(format!("Component spec {id} must declare at least one spatial port"));
    }
    python::version(document)?;
    Ok(ComponentSpec { id, conformance_apis, spatial_required, ports })
}

fn parse_component_ports(value: Option<&Tree>, id: &str) -> SpecResult<OrderedMap<String, SpatialPortSpec>> {
    let mut ports = OrderedMap::new();
    let entries = match value {
        None => return Ok(ports),
        Some(Tree::Mapping(entries)) => entries,
        Some(_) => return Err(SpecError::Contract(format!("Component spec {id} spatial.ports must be a mapping"))),
    };
    for (key, port) in entries {
        let name = python::key_text(key);
        let Some(port) = python::as_mapping(port).filter(|_| !name.is_empty()) else {
            return Err(SpecError::Contract(format!("Component spec {id} has an invalid spatial port")));
        };
        let direction = text_field(port, "direction");
        if !matches!(direction.as_str(), "import" | "export") {
            return Err(SpecError::Contract(format!("Component spec {id} spatial port {name} direction must be import or export")));
        }
        if text_field(port, "semantic").is_empty() {
            return Err(SpecError::Contract(format!("Component spec {id} spatial port {name} must define semantic")));
        }
        ports.insert(name, SpatialPortSpec { direction, required: flag(port, "required", true) });
    }
    Ok(ports)
}
