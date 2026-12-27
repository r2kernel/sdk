//! Field types and the fingerprint of a message.
//!
//! The runtime identifies a message layout by a hash over names, types and
//! nesting. The same hash is computed here, so that a program notices at its
//! start when it was built from other definitions than the runtime uses.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::rc::Rc;

use sha2::{Digest, Sha256};

use crate::error::{At, Error};

/// The runtime refuses messages that nest deeper than this.
const MAX_DEPTH: usize = 128;
/// The runtime refuses messages with more fields than this, those of nested
/// messages counted at every use.
const MAX_EXPANDED_FIELDS: usize = 1 << 16;

#[derive(Debug, PartialEq)]
pub(crate) struct Scalar {
    pub name: &'static str,
    pub rust: &'static str,
    /// The node kind of the runtime.
    kind: u32,
}

const SCALARS: &[Scalar] = &[
    Scalar { name: "uint8", rust: "u8", kind: 3 },
    Scalar { name: "uint16", rust: "u16", kind: 4 },
    Scalar { name: "int32", rust: "i32", kind: 5 },
    Scalar { name: "uint32", rust: "u32", kind: 6 },
    Scalar { name: "int64", rust: "i64", kind: 7 },
    Scalar { name: "float32", rust: "f32", kind: 8 },
    Scalar { name: "float64", rust: "f64", kind: 9 },
    Scalar { name: "bool", rust: "bool", kind: 10 },
    Scalar { name: "string", rust: "String", kind: 11 },
    Scalar { name: "bytes", rust: "Bytes", kind: 12 },
];

impl Scalar {
    pub fn find(name: &str) -> Option<&'static Self> {
        let name = match name {
            "double" => "float64",
            "boolean" => "bool",
            "str" => "string",
            name => name,
        };
        SCALARS.iter().find(|scalar| scalar.name == name)
    }

    fn has_fixed_size(&self) -> bool {
        !matches!(self.name, "string" | "bytes")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Element {
    Scalar(&'static Scalar),
    /// The versioned name, such as `msg.control.v1/ControlCycle`.
    Message(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Type {
    One(Element),
    List(Element),
    Fixed(&'static Scalar, usize),
}

impl Type {
    /// The nested message, if there is one.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::One(Element::Message(name)) | Self::List(Element::Message(name)) => Some(name),
            _ => None,
        }
    }
}

/// The dictionary notation with versioned names.
impl std::fmt::Display for Type {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = |element: &Element| match element {
            Element::Scalar(scalar) => scalar.name.to_string(),
            Element::Message(name) => name.clone(),
        };
        match self {
            Self::One(element) => formatter.write_str(&name(element)),
            Self::List(element) => write!(formatter, "vector<{}>", name(element)),
            Self::Fixed(scalar, count) => write!(formatter, "array<{}, {count}>", scalar.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Field {
    pub name: String,
    pub kind: Type,
    pub optional: bool,
    pub description: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub name: String,
    pub description: String,
    pub fields: Vec<Field>,
    /// Empty until every document was read, and for standard messages.
    pub fingerprint: String,
}

impl Message {
    /// Whether two messages are the same on the wire.
    pub fn same_layout(&self, other: &Self) -> bool {
        let layout = |field: &Field| (field.name.clone(), field.kind.clone(), field.optional);
        self.name == other.name && self.fields.iter().map(layout).eq(other.fields.iter().map(layout))
    }

    /// Whether a value can be made without knowing anything about it.
    pub fn is_all_optional(&self) -> bool {
        self.fields.iter().all(|field| field.optional)
    }
}

/// What a type in one document can refer to.
pub(crate) struct Names<'a> {
    /// The ID of the document.
    pub id: &'a str,
    pub local: BTreeSet<&'a str>,
    pub imports: BTreeMap<String, String>,
    pub defaults: &'a BTreeMap<String, String>,
}

impl Names<'_> {
    pub fn parse(&self, text: &str) -> Result<Type, String> {
        let text = text.trim();
        if let Some(inner) = list_element(text) {
            if is_container(inner) {
                return Err(format!("`{text}` nests a list in a list; put the inner list in a message of its own"));
            }
            return match self.element(inner)? {
                Element::Scalar(scalar) if scalar.name == "bytes" => {
                    Err("a list of bytes is not supported; put the bytes in a message of its own".into())
                }
                element => Ok(Type::List(element)),
            };
        }
        let Some(inner) = text.strip_prefix("array<").and_then(|inner| inner.strip_suffix('>')) else {
            return self.element(text).map(Type::One);
        };
        let (element, count) = inner.rsplit_once(',').ok_or_else(|| format!("`{text}` needs a length: array<T, N>"))?;
        let count = Some(count.trim()).filter(|count| count.chars().all(|digit| digit.is_ascii_digit()));
        let count = count.and_then(|count| count.parse().ok()).filter(|count| *count > 0);
        let count = count.ok_or_else(|| format!("the length of `{text}` must be a positive number"))?;
        match Scalar::find(element.trim()) {
            Some(scalar) if scalar.has_fixed_size() => Ok(Type::Fixed(scalar, count)),
            _ => Err(format!("`{text}`: an array of fixed length holds only numbers or bool; use vector<T>")),
        }
    }

    fn element(&self, text: &str) -> Result<Element, String> {
        let text = text.trim();
        if let Some(scalar) = Scalar::find(text) {
            return Ok(Element::Scalar(scalar));
        }
        if self.local.contains(text) {
            return Ok(Element::Message(format!("{}/{text}", self.id)));
        }
        let Some((namespace, name)) = text.split_once('/') else {
            return Err(format!(
                "unknown type `{text}`; expected a built-in type, a message of this file or <namespace>/<message>"
            ));
        };
        if namespace == self.id || is_versioned(namespace) {
            return Ok(Element::Message(text.into()));
        }
        match self.imports.get(namespace).or_else(|| self.defaults.get(namespace)) {
            Some(version) => Ok(Element::Message(format!("{namespace}.{version}/{name}"))),
            None => Err(format!("the version of `{namespace}` is missing; add `{namespace}: v1` to `imports`")),
        }
    }
}

fn list_element(text: &str) -> Option<&str> {
    let bracketed = || text.strip_prefix("vector<").and_then(|inner| inner.strip_suffix('>'));
    text.strip_suffix("_array").or_else(bracketed).map(str::trim)
}

fn is_container(text: &str) -> bool {
    list_element(text).is_some() || (text.starts_with("array<") && text.ends_with('>'))
}

/// `v1`, `v12`.
pub(crate) fn is_version(text: &str) -> bool {
    text.strip_prefix('v').is_some_and(|number| !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
}

/// Whether the namespace ends in a version, as in `msg.control.v1`.
pub(crate) fn is_versioned(namespace: &str) -> bool {
    namespace.rsplit_once('.').is_some_and(|(_, version)| is_version(version))
}

/// The layout of a message as the runtime writes it down for the fingerprint.
#[derive(Clone)]
struct Graph {
    json: Rc<str>,
    /// Fields, those of nested messages included.
    expanded: usize,
    /// Messages on the longest path down, this one included.
    height: usize,
}

/// Computes fingerprints; every message is worked out once.
pub(crate) struct Fingerprints<'a> {
    /// Finds a message and the file that declares it.
    find: &'a dyn Fn(&str) -> Option<(&'a Path, &'a Message)>,
    done: HashMap<String, Graph>,
    /// The messages between the first one and the current one.
    path: Vec<String>,
}

impl<'a> Fingerprints<'a> {
    pub fn new(find: &'a dyn Fn(&str) -> Option<(&'a Path, &'a Message)>) -> Self {
        Self { find, done: HashMap::new(), path: Vec::new() }
    }

    /// The fingerprint of a message that exists.
    pub fn of(&mut self, reference: &str, file: &'a Path, message: &'a Message) -> Result<String, Error> {
        let graph = self.graph(reference, file, message)?;
        Ok(Sha256::digest(graph.json.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn graph(&mut self, reference: &str, file: &'a Path, message: &'a Message) -> Result<Graph, Error> {
        if let Some(graph) = self.done.get(reference) {
            return Ok(graph.clone());
        }
        self.path.push(reference.into());
        let mut fields = Vec::new();
        let (mut expanded, mut height) = (message.fields.len(), 0);
        for field in &message.fields {
            let at = At::file(file).message(&message.name).field(&field.name);
            let mut nested = None;
            if let Some(name) = field.kind.message() {
                if let Some(start) = self.path.iter().position(|visited| visited == name) {
                    let circle = [&self.path[start..], &[name.to_string()]].concat().join(" -> ");
                    return Err(at.error(format!("a message cannot contain itself: {circle}")));
                }
                let (file, message) = (self.find)(name).ok_or_else(|| at.error(format!("unknown message `{name}`")))?;
                // Checked before the recursion as well, which bounds the stack.
                let depth = self.path.len();
                let limit = |below: usize| match depth + below > MAX_DEPTH {
                    true => Err(at.error(format!("messages are nested deeper than {MAX_DEPTH} levels"))),
                    false => Ok(()),
                };
                limit(1)?;
                let graph = self.graph(name, file, message)?;
                limit(graph.height)?;
                expanded = expanded.saturating_add(graph.expanded);
                height = height.max(graph.height);
                nested = Some(graph.json);
            }
            if expanded > MAX_EXPANDED_FIELDS {
                return Err(at.error(format!(
                    "the message has more than {MAX_EXPANDED_FIELDS} fields, those of nested messages included"
                )));
            }
            let wire = wire(&field.kind, nested.as_deref());
            fields.push(format!(r#"{{"name":{},"optional":{},"wire":{wire}}}"#, quoted(&field.name), field.optional));
        }
        self.path.pop();
        let fields = fields.join(",");
        let json = format!(r#"{{"fields":[{fields}],"format_version":1,"message":{}}}"#, quoted(reference)).into();
        let graph = Graph { json, expanded, height: height + 1 };
        self.done.insert(reference.into(), graph.clone());
        Ok(graph)
    }
}

/// The type of a field in the layout, with its keys in alphabetical order.
fn wire(kind: &Type, nested: Option<&str>) -> String {
    let scalar = |scalar: &Scalar| format!(r#"{{"scalar":{}}}"#, scalar.kind);
    let element = |element: &Element| match element {
        Element::Scalar(kind) => scalar(kind),
        Element::Message(_) => nested.unwrap_or_default().to_string(),
    };
    match kind {
        Type::One(kind) => element(kind),
        Type::List(kind) => format!(r#"{{"vector":{}}}"#, element(kind)),
        Type::Fixed(kind, count) => format!(r#"{{"element":{},"fixed":{count}}}"#, scalar(kind)),
    }
}

/// A JSON string. Characters outside ASCII stay as they are.
pub(crate) fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}
