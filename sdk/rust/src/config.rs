//! The settings file of one subsystem, `<user data>/config`, shared with the
//! Python and C++ SDKs: a YAML mapping read as YAML 1.1.
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::{yaml, Error, Result};

/// The folder of the log and the settings when a program names none, and the
/// settings its package brings. An installed package is read-only, so a program
/// that runs as a package uses the runtime folder of its instance.
pub(crate) fn default_user_data() -> (PathBuf, Option<PathBuf>) {
    let in_working_directory = Path::new("./userdata");
    match std::env::var_os("R2KERNEL_PACKAGE_RUNTIME_DIR").filter(|folder| !folder.is_empty()) {
        Some(folder) => (Path::new(&folder).join("userdata"), Some(in_working_directory.join("config"))),
        None => (in_working_directory.into(), None),
    }
}

/// The loaded settings. Keys are paths such as `device.port` or `device/port`.
#[derive(Debug, Clone)]
pub(crate) struct Config {
    path: PathBuf,
    /// Read as long as `path` does not exist, and never written.
    packaged: Option<PathBuf>,
    data: Map<String, Value>,
}

impl Config {
    /// Reads the file at `path`, else the one at `packaged`. Without both it
    /// creates an empty one.
    pub fn load(path: PathBuf, packaged: Option<PathBuf>) -> Result<Self> {
        let mut config = Self { path, packaged, data: Map::new() };
        config.reload()?;
        Ok(config)
    }

    pub fn reload(&mut self) -> Result<()> {
        let packaged = self.packaged.as_deref().filter(|packaged| !self.path.exists() && packaged.is_file());
        let source = packaged.unwrap_or(&self.path);
        match fs::read_to_string(source) {
            Ok(text) => {
                self.data = match yaml::value(&text).map_err(|error| error_in(source, error))? {
                    Value::Object(data) => data,
                    Value::Null => Map::new(),
                    _ => return Err(error_in(source, "the settings must be a mapping")),
                };
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => self.save(),
            Err(error) => Err(error_in(source, error)),
        }
    }

    pub fn save(&self) -> Result<()> {
        if let Some(folder) = self.path.parent() {
            fs::create_dir_all(folder).map_err(|error| error_in(&self.path, error))?;
        }
        fs::write(&self.path, to_yaml(&self.data)).map_err(|error| error_in(&self.path, error))
    }

    pub fn data(&self) -> &Map<String, Value> {
        &self.data
    }

    /// The value at `path`; a missing value and an explicit null are `None`.
    pub fn get(&self, path: &str) -> Option<&Value> {
        let mut keys = split(path);
        let first = self.data.get(keys.next()?)?;
        keys.try_fold(first, |value, key| value.as_object()?.get(key)).filter(|value| !value.is_null())
    }

    /// Sets the value at `path` and creates the mappings above it.
    pub fn set(&mut self, path: &str, value: Value) {
        let keys: Vec<&str> = split(path).collect();
        let Some((last, parents)) = keys.split_last() else { return };
        let mut current = &mut self.data;
        for key in parents {
            let slot = current.entry(key.to_string()).or_insert(Value::Null);
            if !slot.is_object() {
                *slot = Value::Object(Map::new());
            }
            let Value::Object(next) = slot else { unreachable!("made a mapping above") };
            current = next;
        }
        current.insert(last.to_string(), value);
    }
}

fn error_in(file: &Path, reason: impl std::fmt::Display) -> Error {
    Error::Config(format!("{}: {reason}", file.display()))
}

fn split(path: &str) -> impl Iterator<Item = &str> {
    path.split(['.', '/']).filter(|key| !key.is_empty())
}

/// Block style in the order of the mapping, one empty line after each value of
/// the top level, as the Python SDK writes this file.
fn to_yaml(data: &Map<String, Value>) -> String {
    if data.is_empty() {
        return "{}\n".into();
    }
    let mut output = String::new();
    for (key, value) in data {
        write_entry(&mut output, 0, &scalar_text(key), value);
        output.push('\n');
    }
    output
}

fn write_entry(output: &mut String, indent: usize, key: &str, value: &Value) {
    output.extend(std::iter::repeat_n(' ', indent));
    output.push_str(key);
    output.push(':');
    match value {
        Value::Object(map) if !map.is_empty() => {
            output.push('\n');
            write_mapping(output, indent + 2, map);
        }
        Value::Array(items) if !items.is_empty() => {
            output.push('\n');
            write_sequence(output, indent, items);
        }
        _ => {
            output.push(' ');
            output.push_str(&flow_text(value));
            output.push('\n');
        }
    }
}

fn write_mapping(output: &mut String, indent: usize, map: &Map<String, Value>) {
    for (key, value) in map {
        write_entry(output, indent, &scalar_text(key), value);
    }
}

fn write_sequence(output: &mut String, indent: usize, items: &[Value]) {
    for item in items {
        // Nested blocks are written with their own indentation, then `- `
        // replaces the first two spaces.
        let mut block = String::new();
        match item {
            Value::Object(map) if !map.is_empty() => write_mapping(&mut block, indent + 2, map),
            Value::Array(items) if !items.is_empty() => write_sequence(&mut block, indent + 2, items),
            _ => {
                block.extend(std::iter::repeat_n(' ', indent + 2));
                block.push_str(&flow_text(item));
                block.push('\n');
            }
        }
        block.replace_range(indent..indent + 2, "- ");
        output.push_str(&block);
    }
}

fn flow_text(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => match number.as_f64().filter(|_| number.is_f64()) {
            Some(value) => float_text(value),
            None => number.to_string(),
        },
        Value::String(text) => scalar_text(text),
        Value::Array(_) => "[]".into(),
        Value::Object(_) => "{}".into(),
    }
}

/// YAML 1.1 reads an exponent only after a point and with a sign.
fn float_text(value: f64) -> String {
    let text = format!("{value:?}");
    let Some((mantissa, exponent)) = text.split_once('e') else { return text };
    let mantissa = if mantissa.contains('.') { mantissa.to_string() } else { format!("{mantissa}.0") };
    let sign = if exponent.starts_with('-') { "" } else { "+" };
    format!("{mantissa}e{sign}{exponent}")
}

/// `text` as a plain value when a reader gets the same text back, quoted otherwise.
fn scalar_text(text: &str) -> String {
    if text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')) {
        // A JSON string is a double-quoted YAML value.
        return Value::String(text.into()).to_string();
    }
    let is_plain = |document: String, expected: Value| yaml::value(&document).is_ok_and(|value| value == expected);
    let as_value = is_plain(format!("k: {text}"), serde_json::json!({"k": text}));
    let as_item = is_plain(format!("- {text}"), serde_json::json!([text]));
    let key = yaml::parse(&format!("{text}: 1"));
    let as_key = key.is_ok_and(|document| {
        document.non_text_keys.is_empty() && document.value == serde_json::json!({text: 1})
    });
    if as_value && as_item && as_key { text.into() } else { format!("'{}'", text.replace('\'', "''")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn path(tag: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("r2kernel-rust-config-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder.join("config")
    }

    #[test]
    fn a_missing_file_is_created_and_values_survive_a_reload() {
        let path = path("new");
        let mut config = Config::load(path.clone(), None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
        config.set("device.port", json!("/dev/ttyUSB0"));
        config.set("device/speed", json!(115200));
        config.set("limits", json!({"rates": [1, 2.5, 1e-7], "empty": [], "names": ["no", "010", "a: b", "", "it's"]}));
        config.set("nested", json!([[1, 2], {"a": 1, "b": {"c": null}}, "line\nbreak"]));
        config.save().unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("device:\n  port: /dev/ttyUSB0\n  speed: 115200\n\nlimits:\n"), "{text}");
        assert!(text.contains("  - 'no'\n  - '010'\n  - 'a: b'\n  - ''\n"), "{text}");
        let read = Config::load(path.clone(), None).unwrap();
        assert_eq!(read.data(), config.data(), "{text}");
        assert_eq!(read.get("device.port"), Some(&json!("/dev/ttyUSB0")));
        assert_eq!(read.get("nested.x"), None);
        assert_eq!(read.get(""), None);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_value_replaces_a_scalar_above_it_and_keys_keep_their_text() {
        let path = path("keys");
        let mut config = Config::load(path.clone(), None).unwrap();
        config.set("a", json!(1));
        config.set("a.b", json!(true));
        config.set("on", json!(1));
        config.set("7", json!(null));
        assert_eq!(config.get("a.b"), Some(&json!(true)));
        assert_eq!(config.get("7"), None);
        config.save().unwrap();
        assert_eq!(Config::load(path.clone(), None).unwrap().data(), config.data());
        fs::write(&path, "- 1\n").unwrap();
        assert!(config.reload().unwrap_err().to_string().contains("must be a mapping"));
        let refused = Config::load(path.with_file_name("own"), Some(path.clone())).unwrap_err().to_string();
        assert!(refused.contains(&format!("{}: the settings", path.display())), "{refused}");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
