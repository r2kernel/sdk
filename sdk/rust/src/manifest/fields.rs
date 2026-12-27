//! Reading a manifest file and the common shapes of its fields.
use std::io::ErrorKind;
use std::path::Path;

use serde_json::{Map, Value};

use super::model::ManifestError;
use super::ordered::OrderedMap;
use super::paths::os_error;
use super::python::{self, Mapping};
use super::Result;
use crate::yaml::{self, Key, KeyUse, Tree};

/// A manifest file: its top mapping and the keys written anywhere in it.
pub(super) struct ManifestDocument {
    pub entries: Vec<(Key, Tree)>,
    pub keys: Vec<KeyUse>,
}

/// Reads the mapping in the YAML file at `path`. `label` names the file in
/// errors. An empty file is an empty mapping.
pub(super) fn load_yaml_mapping(path: &Path, label: &str) -> Result<ManifestDocument> {
    let mut title = label.to_string();
    title.get_mut(..1).into_iter().for_each(str::make_ascii_uppercase);
    let shown = path.display();
    let text = std::fs::read_to_string(path).map_err(|error| ManifestError::new(match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => format!("{title} file not found: {shown}"),
        ErrorKind::InvalidData => format!("{title} is not valid UTF-8 text: {shown}"),
        _ => os_error(&error, path),
    }))?;
    let (tree, keys) = yaml::tree(&text).map_err(|error| ManifestError::new(format!("{title} is not valid YAML: {shown}: {error}")))?;
    match tree {
        Tree::Mapping(entries) => Ok(ManifestDocument { entries, keys }),
        other if !python::truthy(&other) => Ok(ManifestDocument { entries: Vec::new(), keys }),
        _ => Err(ManifestError::new(format!("{title} must be a mapping: {shown}"))),
    }
}

/// A field that is empty when missing, and otherwise must be a mapping.
pub(super) fn optional_mapping<'a>(value: Option<&'a Tree>, field_name: &str) -> Result<&'a Mapping> {
    match value.filter(|value| python::truthy(value)) {
        None => Ok(&[]),
        Some(value) => python::as_mapping(value).ok_or_else(|| ManifestError::new(format!("{field_name} must be a mapping"))),
    }
}

/// Text to text. An empty key is dropped.
pub(super) fn string_mapping(value: Option<&Tree>, field_name: &str) -> Result<OrderedMap<String, String>> {
    let entries = optional_mapping(value, field_name)?.iter();
    Ok(entries.map(|(key, item)| (python::strip(&python::text_of_value(&key.meaning)).to_string(), python::stripped(item)))
        .filter(|(key, _)| !key.is_empty()).collect())
}

/// Free-form data that the manifest passes on.
pub(super) fn free_mapping(value: Option<&Tree>, field_name: &str) -> Result<Map<String, Value>> {
    optional_mapping(value, field_name).map(to_json)
}

pub(super) fn to_json(entries: &Mapping) -> Map<String, Value> {
    entries.iter().map(|(key, value)| (json_key(key.clone()), value.clone().into_json(&json_key))).collect()
}

/// JSON has only text keys: the key `on` becomes `true`.
fn json_key(key: Key) -> String {
    match key.meaning {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

pub(super) fn nested_mapping(value: Option<&Tree>, field_name: &str) -> Result<OrderedMap<String, Map<String, Value>>> {
    let mut result = OrderedMap::new();
    for (key, item) in optional_mapping(value, field_name)? {
        let name = python::key_text(key);
        if name.is_empty() {
            return Err(ManifestError::new(format!("{field_name} contains an empty key")));
        }
        let entries = match item {
            Tree::Value(Value::Null) => Map::new(),
            Tree::Mapping(entries) => to_json(entries),
            _ => return Err(ManifestError::new(format!("{field_name}.{name} must be a mapping"))),
        };
        result.insert(name, entries);
    }
    Ok(result)
}

/// A text or a list of texts. Empty texts are dropped.
pub(super) fn string_tuple(value: Option<&Tree>) -> Result<Vec<String>> {
    let Some(value) = value else { return Ok(Vec::new()) };
    let items = match python::as_text(value) {
        Some(text) => vec![python::strip(text).to_string()],
        None => python::iterate(value).ok_or_else(|| ManifestError::new("Expected a string or list of strings"))?
            .iter().map(python::stripped).collect(),
    };
    Ok(items.into_iter().filter(|item| !item.is_empty()).collect())
}

/// Exactly `N` finite numbers.
pub(super) fn float_tuple<const N: usize>(value: Option<&Tree>, default: [f64; N], field_name: &str) -> Result<[f64; N]> {
    let Some(value) = value.filter(|value| python::truthy(value)) else { return Ok(default) };
    let items: &[Tree; N] = match value {
        Tree::Sequence(items) => items.as_slice().try_into().ok(),
        _ => None,
    }.ok_or_else(|| ManifestError::new(format!("{field_name} must contain exactly {N} numbers")))?;
    let mut result = default;
    for (number, item) in result.iter_mut().zip(items) {
        *number = python::float(item).ok_or_else(|| ManifestError::new(format!("{field_name} must contain only numbers")))?;
    }
    if !result.iter().all(|number| number.is_finite()) {
        return Err(ManifestError::new(format!("{field_name} must contain finite numbers")));
    }
    Ok(result)
}
