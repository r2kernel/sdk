//! Actions of the platform: their contracts, the catalog of a provider and the
//! requirements of an App.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::contracts::{relative_spec_path, Contracts, SpecError};
use super::digest::{json_hash, Style};
use super::fields::{to_json, ManifestDocument};
use super::interface::InterfaceSpec;
use super::model::{ActionRequirements, ManifestError, SubsystemManifest};
use super::ordered::OrderedMap;
use super::paths::{leaves_directory, os_error, parent, resolve};
use super::python::{self, get, repr, repr_list, repr_text, repr_tuple, repr_value, Mapping};
use super::Result;
use crate::yaml::{self, Key, KeyUse, Tree};

pub(super) const PLATFORM_API: &str = "api.platform.v1";
const PLATFORM_EXECUTOR: &str = "component.platform_executor.v1";
/// Deeper message nesting is refused before it can exhaust the stack.
const MAX_MESSAGE_DEPTH: usize = 128;

type SpecResult<T> = Result<T, SpecError>;

fn refuse<T>(message: String) -> SpecResult<T> {
    Err(SpecError::Contract(message))
}

/// A type of Action: the fields that name its messages, the texts its
/// `semantics` must have and the effects it may have.
struct ActionType {
    name: &'static str,
    messages: &'static [&'static str],
    semantics: &'static [&'static str],
    effects: &'static [&'static str],
}

const PHYSICAL: &[&str] = &["physical", "irreversible"];
const ACTION_TYPES: [ActionType; 4] = [
    ActionType { name: "task", messages: &["input", "result", "feedback"], semantics: &["preconditions", "completion", "cancel"], effects: PHYSICAL },
    ActionType { name: "observation", messages: &["observation"], semantics: &["source", "freshness"], effects: &["read_only"] },
    ActionType { name: "state", messages: &["input", "observation"], semantics: &["target", "observed"], effects: PHYSICAL },
    ActionType { name: "session", messages: &["input", "observation"], semantics: &["frame", "units", "expiry"], effects: PHYSICAL },
];

/// An Action document with its hashes.
#[derive(Clone)]
struct Action {
    document: Map<String, Value>,
    is_observation: bool,
    /// The references of its messages.
    messages: Vec<String>,
    definition_hash: String,
    layout_hash: String,
}

/// Adds the Actions that a platform executor offers or an App requires.
///
/// Another subsystem of a deployment can use Actions that this process does not
/// know. With `deployed` they are kept in `unresolved_actions`, and only a
/// binding that needs one of them is refused.
pub(super) fn attach_action_contracts(
    mut manifest: SubsystemManifest, document: &ManifestDocument, deployed: bool, contracts: &Contracts,
) -> Result<SubsystemManifest> {
    let shown = manifest.path.display().to_string();
    let refuse = |message: &str| Err(ManifestError::new(format!("{shown}: {message}")));
    let is_app = manifest.role == "app";
    let provides = manifest.provides.values().any(|entry| entry.contract == PLATFORM_EXECUTOR || entry.contract == PLATFORM_API);
    let requirements = manifest.action_requirements();
    if is_app && manifest.requires.values().any(|entry| entry.contract == PLATFORM_EXECUTOR) {
        return refuse("an App must require api.platform.v1 for a platform executor");
    }
    if (provides || get(&document.entries, "platform").is_some()) && (manifest.role != "component" || !provides) {
        return refuse("platform.catalog requires a platform provider Component");
    }
    if !requirements.is_empty() && !is_app {
        return refuse("only an App can require api.platform.v1");
    }
    if !provides && requirements.is_empty() {
        return Ok(manifest);
    }
    let wrapped = |error: SpecError| match error {
        SpecError::Contract(message) | SpecError::Missing(message) | SpecError::Value(message) =>
            ManifestError::new(format!("{shown}: cannot load platform contracts: {message}")),
        other => other.into(),
    };
    let mut actions = OrderedMap::new();
    if provides {
        let path = catalog_path(&manifest.path, get(&document.entries, "platform"))?;
        let catalog = load_catalog(&path, contracts, deployed.then_some(&mut manifest.unresolved_actions)).map_err(wrapped)?;
        for (id, entry) in catalog {
            manifest.platform_catalog.insert(id.clone(), entry.data);
            actions.insert(id, entry.action);
        }
    }
    for (binding, request) in requirements.iter() {
        for name in request.required.iter().chain(&request.optional) {
            if actions.contains_key(name) || manifest.unresolved_actions.contains(name) {
                continue;
            }
            match load_action(name, contracts) {
                Ok(action) => actions.insert(name.clone(), action),
                Err(SpecError::Missing(_)) if !request.required.contains(name) => {}
                Err(SpecError::Missing(_)) if deployed => manifest.unresolved_actions.push(name.clone()),
                Err(SpecError::Missing(_)) => return refuse(&format!("unknown Action {name} in requires.{binding}.actions.required")),
                Err(error) => return Err(wrapped(error)),
            }
        }
    }
    manifest.action_hashes = actions.iter().map(|(id, action)| (id.clone(), action.definition_hash.clone())).collect();
    manifest.action_layout_hashes = actions.iter().map(|(id, action)| (id.clone(), action.layout_hash.clone())).collect();
    Ok(manifest)
}

/// The messages of the Actions in `manifest`. An Action whose definition is not
/// the one that the manifest was checked with is an error.
pub(super) fn action_messages(manifest: &SubsystemManifest, contracts: &Contracts) -> Result<BTreeSet<String>> {
    let mut messages = BTreeSet::new();
    for (id, definition_hash) in manifest.action_hashes.iter() {
        let action = load_action(id, contracts)?;
        if action.definition_hash != *definition_hash || manifest.action_layout_hashes.get(id) != Some(&action.layout_hash) {
            return Err(ManifestError::new(format!("Action changed after manifest validation: {id}")));
        }
        messages.extend(action.messages);
    }
    Ok(messages)
}

/// Refuses a repeated key in a manifest with a platform interface, where it
/// could hide a list of Actions.
pub(super) fn reject_repeated_action_keys(document: &ManifestDocument) -> Result<()> {
    // Python meets the keys level by level and reports the last repeated one.
    let repeated = document.keys.iter().filter(|key| key.repeated && key.key.meaning.is_string()).max_by_key(|key| key.depth);
    let has_platform_binding = || document.keys.iter().any(|key| key.key.meaning == "contract" && key.text.as_deref() == Some(PLATFORM_API));
    match repeated {
        Some(KeyUse { key, line, .. }) if has_platform_binding() =>
            Err(ManifestError::new(format!("Duplicate manifest key {} on line {line}", repr_text(&key.source)))),
        _ => Ok(()),
    }
}

fn catalog_path(manifest: &Path, platform: Option<&Tree>) -> Result<PathBuf> {
    let refuse = |message: &str| Err(ManifestError::new(format!("{}: {message}", manifest.display())));
    let Some(catalog) = platform.and_then(python::as_mapping).and_then(|platform| get(platform, "catalog")) else {
        return refuse("missing platform.catalog");
    };
    let Some(name) = python::as_text(catalog).filter(|name| !python::strip(name).is_empty() && !leaves_directory(Path::new(name))) else {
        return refuse("platform.catalog must be a relative file name");
    };
    let directory = parent(manifest);
    let resolved = resolve(&directory.join(name))?;
    if !resolved.starts_with(directory) || !resolved.is_file() {
        return refuse(&format!("platform.catalog must name an existing file within the manifest directory: {name}"));
    }
    Ok(resolved)
}

struct CatalogEntry {
    action: Action,
    /// The Action document with the hashes, the provider and its resources.
    data: Map<String, Value>,
}

/// The Actions of a platform catalog by ID. An Action without a document is an
/// error, or it goes to `unresolved`.
fn load_catalog(path: &Path, contracts: &Contracts, mut unresolved: Option<&mut Vec<String>>) -> SpecResult<OrderedMap<String, CatalogEntry>> {
    let shown = path.display();
    let text = std::fs::read_to_string(path).map_err(|error| SpecError::Value(os_error(&error, path)))?;
    let document = read_action_document(&text, &shown.to_string())?;
    let entries = match get(&document, "entries") {
        Some(Tree::Sequence(entries)) if !entries.is_empty() && has_exactly(&document, &["kind", "version", "entries"])
            && is_text(get(&document, "kind"), "platform_catalog") && is_version_one(&document) => entries,
        _ => return refuse(format!("{shown}: expected a version 1 platform_catalog with nonempty entries")),
    };
    let mut catalog = OrderedMap::new();
    for entry in entries {
        let Some(entry) = python::as_mapping(entry).filter(|entry| has_exactly(entry, &["id", "provider", "resources"])) else {
            return refuse(format!("{shown}: each entry requires id, provider and resources"));
        };
        let id = action_id(get(entry, "id"))?;
        if catalog.contains_key(id) || unresolved.as_ref().is_some_and(|ids| ids.iter().any(|known| known == id)) {
            return refuse(format!("{shown}: duplicate Action {id}"));
        }
        let Some(provider) = get(entry, "provider").and_then(python::as_text).filter(|name| is_name(name)) else {
            return refuse(format!("{shown}: invalid provider for {id}"));
        };
        let resources = names(get(entry, "resources"), &format!("{id}.resources"))?;
        let action = match (load_action(id, contracts), &mut unresolved) {
            (Err(SpecError::Missing(_)), Some(unresolved)) => {
                unresolved.push(id.into());
                continue;
            }
            (action, _) => action?,
        };
        if !action.is_observation && resources.is_empty() {
            return refuse(format!("{shown}: {id} requires at least one resource"));
        }
        let mut data = action.document.clone();
        data.insert("definition_hash".into(), action.definition_hash.clone().into());
        data.insert("layout_hash".into(), action.layout_hash.clone().into());
        data.insert("provider".into(), provider.into());
        data.insert("resources".into(), resources.into());
        catalog.insert(id.to_string(), CatalogEntry { action, data });
    }
    Ok(catalog)
}

/// The `actions` of an `api.platform.v1` requirement.
pub(super) fn parse_action_requirements(value: Option<&Tree>, field: &str) -> SpecResult<ActionRequirements> {
    let known = |key: &Key| key.meaning == "required" || key.meaning == "optional";
    let Some(actions) = value.and_then(python::as_mapping).filter(|actions| actions.iter().all(|(key, _)| known(key))) else {
        return refuse(format!("{field} must be a mapping containing only required and optional lists"));
    };
    let list = |name: &str| match get(actions, name) {
        None => Ok(Vec::new()),
        value => names(value, &format!("{field}.{name}")),
    };
    let actions = ActionRequirements { required: list("required")?, optional: list("optional")? };
    if actions.required.iter().any(|name| actions.optional.contains(name)) {
        return refuse(format!("{field} lists a required Action as optional"));
    }
    for id in actions.required.iter().chain(&actions.optional) {
        validate_action_id(id)?;
    }
    Ok(actions)
}

fn is_name(name: &str) -> bool {
    !name.is_empty() && python::strip(name) == name
}

/// A list of different names.
fn names(value: Option<&Tree>, field: &str) -> SpecResult<Vec<String>> {
    let items = match value {
        Some(Tree::Sequence(items)) => items.iter().map(|item| python::as_text(item).filter(|name| is_name(name))).collect::<Option<Vec<_>>>(),
        _ => None,
    };
    let Some(items) = items else { return refuse(format!("{field} must be a list of nonempty names")) };
    if items.iter().collect::<BTreeSet<_>>().len() != items.len() {
        return refuse(format!("{field} contains duplicate names"));
    }
    Ok(items.into_iter().map(String::from).collect())
}

/// Reads a document in which every key must be a different, nonempty text.
fn read_action_document(text: &str, source: &str) -> SpecResult<Vec<(Key, Tree)>> {
    let invalid = |reason: String| SpecError::Contract(format!("{source}: invalid document: {reason}"));
    let (tree, keys) = yaml::tree(text).map_err(|error| invalid(error.to_string()))?;
    let is_blank = |key: &Key| key.meaning.as_str().is_none_or(|name| python::strip(name).is_empty());
    // Python meets the keys level by level and stops at the first bad one.
    if let Some(bad) = keys.iter().filter(|key| key.merge || key.repeated || is_blank(&key.key)).min_by_key(|key| key.depth) {
        return Err(invalid(match bad.merge {
            true => format!("line {}: this document cannot use the merge key <<", bad.line),
            false => format!("Expected unique nonempty string keys, found {}", repr_value(&bad.key.meaning)),
        }));
    }
    match tree {
        Tree::Mapping(entries) => Ok(entries),
        _ => refuse(format!("{source}: expected a mapping")),
    }
}

fn has_exactly(document: &Mapping, names: &[&str]) -> bool {
    document.len() == names.len() && names.iter().all(|name| get(document, name).is_some())
}

fn is_text(value: Option<&Tree>, expected: &str) -> bool {
    value.and_then(python::as_text) == Some(expected)
}

/// The integer 1. Neither `true` nor `1.0` will do.
fn is_version_one(document: &Mapping) -> bool {
    matches!(get(document, "version"), Some(Tree::Value(Value::Number(version))) if version.as_i64() == Some(1))
}

fn action_id(value: Option<&Tree>) -> SpecResult<&str> {
    match value.and_then(python::as_text) {
        Some(id) => validate_action_id(id).map(|()| id),
        None => refuse(format!("Expected a versioned Action id, found {}", value.map_or_else(|| "None".into(), repr))),
    }
}

/// `action.<at least two segments>.v<number>`.
fn validate_action_id(id: &str) -> SpecResult<()> {
    let segments = id.strip_prefix("action.").map(|rest| rest.split('.').collect::<Vec<_>>()).unwrap_or_default();
    match segments.split_last() {
        Some((version, names)) if names.len() >= 2 && is_version(version) && names.iter().all(|name| is_segment(name)) => Ok(()),
        _ => refuse(format!("Expected a versioned Action id, found {}", repr_text(id))),
    }
}

/// `msg.<segments>.v<number>/<Name>`, split at the slash.
fn message_reference(reference: &str) -> Option<(&str, &str)> {
    let (namespace, name) = reference.split_once('/')?;
    let segments = namespace.strip_prefix("msg.")?.split('.').collect::<Vec<_>>();
    let (version, names) = segments.split_last()?;
    let is_identifier = !name.is_empty() && !name.starts_with(|first: char| first.is_ascii_digit())
        && name.chars().all(|character| character == '_' || character.is_ascii_alphanumeric());
    (is_identifier && !names.is_empty() && is_version(version) && names.iter().all(|name| is_segment(name))).then_some((namespace, name))
}

fn is_version(text: &str) -> bool {
    text.strip_prefix('v').is_some_and(|number| {
        number.starts_with(|first| ('1'..='9').contains(&first)) && number.chars().all(|digit| digit.is_ascii_digit())
    })
}

fn is_segment(text: &str) -> bool {
    text.starts_with(|first: char| first.is_ascii_lowercase())
        && text.chars().all(|character| character == '_' || character.is_ascii_lowercase() || character.is_ascii_digit())
}

/// Reads one Action and checks every message it names.
fn load_action(id: &str, contracts: &Contracts) -> SpecResult<Action> {
    validate_action_id(id)?;
    let relative = relative_spec_path("actions", id).map_err(SpecError::Value)?;
    let document = contracts.find(&relative)?.ok_or_else(|| SpecError::Missing(format!("Unknown action: {id}")))?;
    let source = document.source.display().to_string();
    let document = read_action_document(&document.text, &source)?;
    if !is_version_one(&document) || !is_text(get(&document, "kind"), "action") || !is_text(get(&document, "id"), id) {
        return refuse(format!("{source}: expected action {id} with version 1"));
    }
    let declared = get(&document, "type");
    let Some(kind) = ACTION_TYPES.iter().find(|kind| is_text(declared, kind.name)) else {
        return refuse(format!("{id}: unsupported action type {}", declared.map_or_else(|| "None".into(), repr)));
    };
    let expected = ["version", "id", "kind", "description", "type", "effect", "semantics"].iter().chain(kind.messages)
        .map(|name| name.to_string()).collect::<BTreeSet<_>>();
    let written = document.iter().map(|(key, _)| key.source.clone()).collect::<BTreeSet<_>>();
    if written != expected {
        let difference = written.symmetric_difference(&expected).cloned().collect::<Vec<_>>();
        return refuse(format!("{id}: missing or unexpected fields {}", repr_list(&difference)));
    }
    let is_filled = |value: Option<&Tree>| value.and_then(python::as_text).is_some_and(|text| !python::strip(text).is_empty());
    if !is_filled(get(&document, "description")) {
        return refuse(format!("{id}: description must be a nonempty string"));
    }
    if !kind.effects.iter().any(|effect| is_text(get(&document, "effect"), effect)) {
        return refuse(format!("{id}: invalid effect for {}", kind.name));
    }
    let semantics = get(&document, "semantics").and_then(python::as_mapping).unwrap_or_default();
    if kind.semantics.iter().any(|name| get(semantics, name).is_none()) || !semantics.iter().all(|(_, value)| is_filled(Some(value))) {
        return refuse(format!("{id}: semantics requires nonempty values for {}", repr_tuple(kind.semantics)));
    }
    let messages = kind.messages.iter().filter_map(|name| get(&document, name)).collect::<Vec<_>>();
    let layout = json!(message_layouts(id, &messages, contracts)?);
    let document = to_json(&document);
    Ok(Action {
        is_observation: kind.name == "observation",
        messages: messages.iter().filter_map(|reference| python::as_text(reference)).map(str::to_string).collect(),
        definition_hash: json_hash(&Value::Object(document.clone()), Style::Compact),
        layout_hash: json_hash(&layout, Style::Default),
        document,
    })
}

/// The fields of every message that an Action can carry, without the texts that
/// only describe them.
fn message_layouts(id: &str, references: &[&Tree], contracts: &Contracts) -> SpecResult<Map<String, Value>> {
    let mut layouts = Layouts { id, contracts, sets: OrderedMap::new(), visiting: Vec::new(), fields: Map::new() };
    for reference in references {
        match python::as_text(reference) {
            Some(reference) => layouts.visit(reference)?,
            None => return refuse(format!("{id}: expected a versioned message reference, found {}", repr(reference))),
        }
    }
    Ok(layouts.fields)
}

struct Layouts<'a> {
    id: &'a str,
    contracts: &'a Contracts<'a>,
    sets: OrderedMap<String, InterfaceSpec>,
    visiting: Vec<String>,
    fields: Map<String, Value>,
}

impl Layouts<'_> {
    fn visit(&mut self, reference: &str) -> SpecResult<()> {
        let id = self.id;
        let Some((namespace, name)) = message_reference(reference) else {
            return refuse(format!("{id}: expected a versioned message reference, found {}", repr_text(reference)));
        };
        if self.fields.contains_key(reference) {
            return Ok(());
        }
        if self.visiting.iter().any(|open| open == reference) {
            return refuse(format!("{id}: cyclic message dependency {reference}"));
        }
        if self.visiting.len() >= MAX_MESSAGE_DEPTH {
            return refuse(format!("{id}: messages are nested deeper than {MAX_MESSAGE_DEPTH} levels at {reference}"));
        }
        if !self.sets.contains_key(namespace) {
            let set = self.contracts.message_set(namespace)?
                .ok_or_else(|| SpecError::Contract(format!("{id}: missing message set for {reference}")))?;
            self.sets.insert(namespace.into(), set);
        }
        let message = self.sets.get(namespace).filter(|set| set.id == namespace).and_then(|set| set.messages.get(name));
        let Some(fields) = message.cloned() else { return refuse(format!("{id}: unresolved message {reference}")) };
        self.visiting.push(reference.into());
        for field in &fields {
            let element = element_type(&field.type_name);
            if element.contains('/') {
                self.visit(element)?;
            }
        }
        self.visiting.pop();
        let layout = fields.iter().map(|field| json!([field.name, field.type_name, field.optional])).collect();
        self.fields.insert(reference.into(), Value::Array(layout));
        Ok(())
    }
}

/// The type inside any arrays and vectors.
fn element_type(type_name: &str) -> &str {
    let mut element = type_name;
    loop {
        element = if let Some(inner) = element.strip_suffix("_array") {
            inner
        } else if let Some(inner) = element.strip_prefix("vector<").and_then(|inner| inner.strip_suffix('>')) {
            inner
        } else if let Some((inner, _)) = element.strip_prefix("array<").and_then(|inner| inner.strip_suffix('>')?.rsplit_once(',')) {
            inner
        } else {
            return element;
        };
    }
}
