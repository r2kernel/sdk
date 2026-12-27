//! Reads the message definitions of spec directories.
//!
//! The rules are those of the Python SDK (`r2kernel/interface/loader.py`) and
//! of the runtime. Where the two differ, the stricter one applies: a definition
//! that one of them refuses or reads differently cannot be used in a running
//! system. One case is not noticed: `optional: yes` is true here and in Python,
//! but the runtime accepts only `true` and `false`.
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{At, Error};
use crate::names::pascal_case;
use crate::schema::{is_version, is_versioned, Field, Fingerprints, Message, Names, Scalar};
use crate::standard::Standard;
use crate::yaml;

/// Deepest nesting of directories, the limit of the Python SDK.
const MAX_DIRECTORIES: usize = 16;

/// The messages of one document: a message set, or the messages an API contract
/// declares itself.
#[derive(Debug, Clone)]
pub(crate) struct Set {
    pub id: String,
    pub file: PathBuf,
    pub description: String,
    pub messages: Vec<Message>,
    /// The `r2kernel` crate already has the types of this set.
    pub standard: bool,
}

pub(crate) struct Dictionary {
    pub sets: Vec<Set>,
}

/// The kinds of documents that can declare messages, by their directory.
#[derive(Clone, Copy, PartialEq)]
enum Tree {
    Messages,
    Apis,
}

impl Dictionary {
    /// Reads every message of `roots`. Standard messages come from `standard`;
    /// without it, `roots` are the standard dictionary itself.
    pub fn read(roots: &[PathBuf], standard: Option<Standard>) -> Result<Self, Error> {
        let mut documents: BTreeMap<String, (Tree, PathBuf, String)> = BTreeMap::new();
        for root in roots {
            for (tree, directory) in [(Tree::Messages, "messages"), (Tree::Apis, "apis")] {
                for (path, file) in yaml_files(root, directory)? {
                    let text = read_text(&file)?;
                    match documents.get(&path) {
                        Some((_, first, other)) if *other != text => {
                            return Err(At::file(&file).error(format!(
                                "another definition of this document is in {}; one ID has one definition",
                                first.display()
                            )));
                        }
                        Some(_) => {}
                        None => drop(documents.insert(path, (tree, file, text))),
                    }
                }
            }
        }
        let own_defaults = roots.iter().map(|root| root.join("defaults.yaml")).find(|file| file.exists());
        let defaults = match (&own_defaults, &standard) {
            (Some(file), _) => read_defaults(file)?,
            (None, Some(standard)) => standard.defaults.clone(),
            (None, None) => BTreeMap::new(),
        };
        let mut sets = Vec::new();
        for (path, (tree, file, text)) in documents {
            let document = parse(&file, &text)?;
            let id = check_header(&document, tree, &path, &file)?;
            let set = read_set(&document, tree, id, &file, &defaults)?;
            // Most API contracts declare no messages.
            if set.messages.is_empty() {
                continue;
            }
            if !standard.as_ref().map_or(Ok(false), |standard| standard.has(&set))? {
                sets.push(set);
            }
        }
        sets.extend(standard.into_iter().flat_map(|standard| standard.sets));
        let mut dictionary = Self { sets };
        dictionary.compute_fingerprints()?;
        Ok(dictionary)
    }

    fn compute_fingerprints(&mut self) -> Result<(), Error> {
        let mut places: HashMap<String, (&Path, &Message)> = HashMap::new();
        for set in &self.sets {
            for message in &set.messages {
                let reference = format!("{}/{}", set.id, message.name);
                if let Some((first, _)) = places.insert(reference, (&set.file, message)) {
                    let reason = format!("{} declares a message with the same name", first.display());
                    return Err(At::file(&set.file).message(&message.name).error(reason));
                }
            }
        }
        let find = |reference: &str| places.get(reference).copied();
        let mut fingerprints = Fingerprints::new(&find);
        let mut results = Vec::new();
        for set in self.sets.iter().filter(|set| !set.standard) {
            for message in &set.messages {
                results.push(fingerprints.of(&format!("{}/{}", set.id, message.name), &set.file, message)?);
            }
        }
        let messages = self.sets.iter_mut().filter(|set| !set.standard).flat_map(|set| &mut set.messages);
        for (message, fingerprint) in messages.zip(results) {
            message.fingerprint = fingerprint;
        }
        Ok(())
    }
}

/// The YAML files below `root/directory`, by their path from `root`.
pub(crate) fn yaml_files(root: &Path, directory: &str) -> Result<BTreeMap<String, PathBuf>, Error> {
    let mut files = BTreeMap::new();
    if !root.is_dir() {
        return Err(At::file(root).error("there is no such spec directory"));
    }
    let mut open = vec![(directory.to_string(), 0)];
    while let Some((path, depth)) = open.pop() {
        let current = root.join(&path);
        if depth == 0 && !current.exists() {
            continue;
        }
        let unreadable = |error: std::io::Error| At::file(&current).error(format!("cannot be read: {error}"));
        if depth > MAX_DIRECTORIES {
            return Err(At::file(&current).error(format!("nested deeper than {MAX_DIRECTORIES} directories")));
        }
        for entry in fs::read_dir(&current).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let file = entry.path();
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| At::file(&file).error("the file name is not UTF-8"))?;
            let path = format!("{path}/{name}");
            // Follows links, so that a broken one is an error.
            let kind = fs::metadata(&file).map_err(|error| At::file(&file).error(format!("cannot be read: {error}")))?;
            if kind.is_dir() {
                open.push((path, depth + 1));
            } else if name.ends_with(".yaml") {
                files.insert(path, file);
            }
        }
    }
    Ok(files)
}

fn read_text(file: &Path) -> Result<String, Error> {
    fs::read_to_string(file).map_err(|error| At::file(file).error(format!("cannot be read: {error}")))
}

/// Parses a document. A repeated key would silently drop a definition.
fn parse(file: &Path, text: &str) -> Result<Value, Error> {
    let at = At::file(file);
    let document = yaml::parse(text).map_err(|error| at.error(error.to_string().replace('\n', " ")))?;
    if let Some(repeated) = document.duplicates.first() {
        return Err(at.error(format!("line {}: the key `{}` is repeated", repeated.line, repeated.key)));
    }
    if let Some(messages) = document.value["messages"].as_object() {
        if let Some(name) = document.non_text_keys.iter().find(|name| messages.contains_key(&name.key)) {
            return Err(at.error(format!("line {}: YAML does not read the name {} as text; quote it", name.line, name.key)));
        }
    }
    Ok(document.value)
}

/// `defaults.yaml`: the version of each namespace that a document may leave out.
pub(crate) fn read_defaults(file: &Path) -> Result<BTreeMap<String, String>, Error> {
    let document = parse(file, &read_text(file)?)?;
    let at = At::file(file);
    if !document.is_object() {
        return Err(at.error("expected a mapping"));
    }
    if document.get("version").is_some_and(|version| *version != 1) {
        return Err(at.error("`version` must be 1"));
    }
    if document.get("kind").is_some_and(|kind| kind != "namespace_defaults") {
        return Err(at.error("`kind` must be namespace_defaults"));
    }
    versions(&document["namespaces"], "namespaces", at)
}

/// A mapping of namespaces to versions.
pub(crate) fn versions(value: &Value, key: &str, at: At) -> Result<BTreeMap<String, String>, Error> {
    let entries = match value {
        Value::Null => return Ok(BTreeMap::new()),
        Value::Object(entries) => entries,
        _ => return Err(at.error(format!("`{key}` must map namespaces to versions"))),
    };
    let mut versions = BTreeMap::new();
    for (namespace, version) in entries {
        if is_versioned(namespace) {
            return Err(at.error(format!("`{key}`: write `{namespace}` without its version")));
        }
        let version = version.as_str().filter(|version| is_version(version));
        let version = version.ok_or_else(|| at.error(format!("`{key}`: the version of `{namespace}` must look like v1")))?;
        versions.insert(namespace.clone(), version.into());
    }
    Ok(versions)
}

/// Checks the header and returns the ID, which must name the path.
fn check_header(document: &Value, tree: Tree, path: &str, file: &Path) -> Result<String, Error> {
    let at = At::file(file);
    if !document.is_object() {
        return Err(at.error("expected a mapping"));
    }
    if let Some(key) = ["schema_version", "namespace"].into_iter().find(|key| document.get(key).is_some()) {
        return Err(at.error(format!("`{key}` is an old header; use `version`, `id` and `kind`")));
    }
    if tree == Tree::Messages && document["kind"] != "message_set" {
        return Err(at.error("`kind` must be message_set"));
    }
    if tree == Tree::Messages && document["version"] != 1 {
        return Err(at.error("`version` must be 1"));
    }
    let segments: Vec<&str> = path.trim_end_matches(".yaml").split('/').skip(1).collect();
    if segments.len() < 3 || segments.iter().any(|segment| segment.is_empty() || segment.contains('.')) {
        return Err(at.error("the path must be <messages or apis>/<kind>/<vendor>/.../<version>.yaml, without other dots"));
    }
    let expected = segments.join(".");
    match document["id"].as_str().map(str::trim) {
        Some(id) if id == expected => Ok(expected),
        Some(id) => Err(at.error(format!("`id` is {id}, but a document at this path must have the ID {expected}"))),
        None => Err(at.error(format!("`id` is missing; it must be {expected}"))),
    }
}

/// Reads the messages of a document whose header was checked.
pub(crate) fn read_message_set(
    document: &Value,
    id: String,
    file: &Path,
    defaults: &BTreeMap<String, String>,
) -> Result<Set, Error> {
    read_set(document, Tree::Messages, id, file, defaults)
}

fn read_set(
    document: &Value,
    tree: Tree,
    id: String,
    file: &Path,
    defaults: &BTreeMap<String, String>,
) -> Result<Set, Error> {
    let at = At::file(file);
    let mut declared: Vec<(String, String, &[Value])> = Vec::new();
    match &document["messages"] {
        Value::Object(messages) => {
            for (name, message) in messages {
                let at = at.message(name);
                check_name(name, at)?;
                if Scalar::find(name).is_some() {
                    return Err(at.error("this is the name of a built-in type"));
                }
                let fields = match message.get("fields") {
                    Some(Value::Array(fields)) => fields.as_slice(),
                    Some(Value::Null) => &[],
                    _ => return Err(at.error("`fields` must be a list")),
                };
                declared.push((name.clone(), text(&message["description"], "description", at)?, fields));
            }
        }
        Value::Null if tree == Tree::Apis || document.get("messages").is_some() => {}
        _ => return Err(at.error("`messages` must map names to messages")),
    }
    if tree == Tree::Apis {
        add_argument_messages(document, at, &mut declared)?;
    }
    let names = Names {
        id: &id,
        local: declared.iter().map(|(name, _, _)| name.as_str()).collect(),
        imports: versions(&document["imports"], "imports", at)?,
        defaults,
    };
    let mut messages = Vec::new();
    for (name, description, fields) in &declared {
        messages.push(Message {
            name: name.clone(),
            description: description.clone(),
            fields: read_fields(fields, &names, at.message(name))?,
            fingerprint: String::new(),
        });
    }
    let description = text(&document["description"], "description", at)?;
    Ok(Set { id, file: file.into(), description, messages, standard: false })
}

/// An endpoint may list its arguments instead of naming a request message. The
/// runtime then makes a message of them.
fn add_argument_messages<'a>(
    document: &'a Value,
    at: At,
    declared: &mut Vec<(String, String, &'a [Value])>,
) -> Result<(), Error> {
    for (list, name_key, kind) in
        [("controls", "topic", "Control"), ("procedures", "name", "Procedure"), ("operations", "name", "Operation")]
    {
        let endpoints = match &document[list] {
            Value::Null => continue,
            Value::Array(endpoints) => endpoints,
            _ => return Err(at.error(format!("`{list}` must be a list"))),
        };
        for endpoint in endpoints {
            let arguments = match &endpoint["args"] {
                Value::Null => continue,
                Value::Array(arguments) if arguments.is_empty() => continue,
                Value::Array(arguments) => arguments,
                _ => return Err(at.error(format!("`args` in `{list}` must be a list"))),
            };
            let name = endpoint[name_key].as_str().map(str::trim).filter(|name| !name.is_empty());
            let name = name.ok_or_else(|| at.error(format!("an entry of `{list}` has no `{name_key}`")))?;
            if !endpoint["request"].is_null() {
                return Err(at.error(format!("{kind} `{name}` has both `request` and `args`")));
            }
            let base = format!("{}Args", pascal_case(name));
            let taken = |name: &String| declared.iter().any(|(declared, _, _)| declared == name);
            let numbered = (2..).map(|number| format!("{base}{number}"));
            let message = std::iter::once(base.clone()).chain(numbered).find(|name| !taken(name)).unwrap_or(base);
            declared.push((message, format!("Arguments of the {kind} `{name}`."), arguments));
        }
    }
    Ok(())
}

fn read_fields(values: &[Value], names: &Names, at: At) -> Result<Vec<Field>, Error> {
    let mut fields: Vec<Field> = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let position = index + 1;
        let name = value["name"].as_str().ok_or_else(|| {
            at.error(format!("field number {position} has no `name`; a name such as no or 1 needs quotes"))
        })?;
        let at = at.field(name);
        check_name(name, at)?;
        if fields.iter().any(|field| field.name == name) {
            return Err(at.error("the field is declared twice"));
        }
        let kind = value["type"].as_str().ok_or_else(|| at.error("the `type` is missing"))?;
        let optional = match value.get("optional") {
            None => false,
            Some(Value::Bool(optional)) => *optional,
            Some(_) => return Err(at.error("`optional` must be true or false")),
        };
        fields.push(Field {
            name: name.into(),
            kind: names.parse(kind).map_err(|reason| at.error(reason))?,
            optional,
            description: text(&value["description"], "description", at)?,
        });
    }
    Ok(fields)
}

/// Python removes spaces around a name and the runtime does not.
fn check_name(name: &str, at: At) -> Result<(), Error> {
    match name.is_empty() || name.trim() != name {
        true => Err(at.error("the name is empty or has spaces around it")),
        false => Ok(()),
    }
}

/// A text that may be missing.
fn text(value: &Value, key: &str, at: At) -> Result<String, Error> {
    match value {
        Value::Null => Ok(String::new()),
        Value::String(text) => Ok(text.clone()),
        Value::Bool(_) | Value::Number(_) => Ok(value.to_string()),
        _ => Err(at.error(format!("`{key}` must be text"))),
    }
}
