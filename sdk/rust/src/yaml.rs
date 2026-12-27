//! Manifests, contracts and configuration files, read as Python reads them.
//!
//! Python's loader follows YAML 1.1: a plain `no` is false, `010` is eight and
//! `1:30` is ninety. The parser used here follows YAML 1.2 and reports plain
//! text, so this module decides what a plain value means. A quoted value is
//! always text.
use std::collections::HashMap;

use saphyr_parser::{Event, Parser, ScalarStyle, Tag};
use serde_json::{Number, Value};

/// Deepest nesting of a document. Deeper input is refused, not recursed into.
const MAX_DEPTH: usize = 128;
/// Most values one document may expand to, aliases included.
const MAX_VALUES: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct YamlError(pub String);

impl std::fmt::Display for YamlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}
impl std::error::Error for YamlError {}

/// A repeated key of one mapping. The last value wins, as in Python; callers
/// that must not lose a declaration check this list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DuplicateKey {
    pub key: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Document {
    pub value: Value,
    pub duplicates: Vec<DuplicateKey>,
    /// Keys that are not text in YAML 1.1, such as a plain `1` or `on`. They
    /// appear in `value` with their source text.
    pub non_text_keys: Vec<DuplicateKey>,
}

/// A document whose mapping keys keep their meaning: the plain key `on` is
/// true, while `"on"` is text. Each key appears once, with its last value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tree {
    Value(Value),
    Sequence(Vec<Tree>),
    Mapping(Vec<(Key, Tree)>),
}

/// A mapping key as it is written, and what it means.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Key {
    pub source: String,
    pub meaning: Value,
}

/// One written key. Strict readers refuse some of them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyUse {
    pub key: Key,
    pub line: usize,
    /// How many mappings and lists enclose the mapping of this key.
    pub depth: usize,
    /// The same key came before it in the same mapping.
    pub repeated: bool,
    /// The plain key `<<`.
    pub merge: bool,
    /// The value, if it is text. A repeated key may hide it in the tree.
    pub text: Option<String>,
}

impl Tree {
    /// The value as JSON; `name` chooses the text of a key.
    pub fn into_json(self, name: &impl Fn(Key) -> String) -> Value {
        match self {
            Self::Value(value) => value,
            Self::Sequence(items) => Value::Array(items.into_iter().map(|item| item.into_json(name)).collect()),
            Self::Mapping(entries) => Value::Object(entries.into_iter().map(|(key, value)| (name(key), value.into_json(name))).collect()),
        }
    }
}

enum Node {
    Value(Value),
    Mapping(Vec<Entry>),
    Sequence(Vec<Node>),
}

struct Entry {
    key: Key,
    line: usize,
    /// The plain key `<<`.
    merge: bool,
    value: Node,
}

/// Reads one document. An empty text is `null`.
pub(crate) fn parse(text: &str) -> Result<Document, YamlError> {
    let (tree, keys) = tree(text)?;
    let positions = |wanted: &dyn Fn(&KeyUse) -> bool| -> Vec<DuplicateKey> {
        keys.iter().filter(|key| wanted(key)).map(|key| DuplicateKey { key: key.key.source.clone(), line: key.line }).collect()
    };
    Ok(Document {
        duplicates: positions(&|key| key.repeated),
        non_text_keys: positions(&|key| !key.merge && !key.key.meaning.is_string()),
        value: tree.into_json(&|key| key.source),
    })
}

/// Reads one document with the meaning of its keys, and lists every written key.
pub(crate) fn tree(text: &str) -> Result<(Tree, Vec<KeyUse>), YamlError> {
    if let Some(character) = text.chars().find(|character| character.is_control() && !matches!(character, '\t' | '\n' | '\r' | '\u{85}')) {
        return Err(YamlError(format!("the character U+{:04X} is not allowed", u32::from(character))));
    }
    let mut reader = Reader { events: Parser::new_from_str(text), anchors: HashMap::new(), values: 0 };
    let mut root = None;
    while let Some((event, line)) = reader.next()? {
        match event {
            Event::StreamStart | Event::DocumentStart(_) | Event::DocumentEnd | Event::StreamEnd | Event::Nothing => {}
            event if root.is_none() => root = Some(reader.node(event, line, 0)?),
            _ => return Err(YamlError(format!("line {line}: expected a single document"))),
        }
    }
    let mut keys = Vec::new();
    let tree = root.map_or(Ok(Tree::Value(Value::Null)), |root| resolve(root, 0, &mut keys))?;
    Ok((tree, keys))
}

/// Reads one document and returns only its value.
pub(crate) fn value(text: &str) -> Result<Value, YamlError> {
    parse(text).map(|document| document.value)
}

struct Reader<'input> {
    events: Parser<'input, saphyr_parser::StrInput<'input>>,
    anchors: HashMap<usize, Node>,
    values: usize,
}

impl<'input> Reader<'input> {
    fn next(&mut self) -> Result<Option<(Event<'input>, usize)>, YamlError> {
        match self.events.next() {
            None => Ok(None),
            Some(Ok((event, span))) => Ok(Some((event, span.start.line()))),
            Some(Err(error)) => Err(YamlError(error.to_string())),
        }
    }

    fn required(&mut self) -> Result<(Event<'input>, usize), YamlError> {
        self.next()?.ok_or_else(|| YamlError("the document ends inside a value".into()))
    }

    fn count(&mut self, values: usize) -> Result<(), YamlError> {
        self.values += values;
        if self.values > MAX_VALUES {
            return Err(YamlError(format!("the document expands to more than {MAX_VALUES} values")));
        }
        Ok(())
    }

    fn node(&mut self, event: Event<'input>, line: usize, depth: usize) -> Result<Node, YamlError> {
        if depth > MAX_DEPTH {
            return Err(YamlError(format!("line {line}: nested deeper than {MAX_DEPTH} levels")));
        }
        self.count(1)?;
        let (node, anchor) = match event {
            Event::Alias(anchor) => {
                let (copy, size) = self.anchors.get(&anchor).map(copy_node)
                    .ok_or_else(|| YamlError(format!("line {line}: unknown alias")))?;
                self.count(size)?;
                return Ok(copy);
            }
            // These have a meaning only as keys.
            Event::Scalar(text, ScalarStyle::Plain, _, None) if text == "<<" || text == "=" =>
                return Err(YamlError(format!("line {line}: a value cannot be a plain {text}"))),
            Event::Scalar(text, style, anchor, tag) => (Node::Value(scalar(&text, style, tag.as_deref(), line)?), anchor),
            Event::SequenceStart(anchor, tag) => {
                collection_tag(tag.as_deref(), "seq", line)?;
                let mut items = Vec::new();
                loop {
                    let (event, line) = self.required()?;
                    if matches!(event, Event::SequenceEnd) {
                        break;
                    }
                    items.push(self.node(event, line, depth + 1)?);
                }
                (Node::Sequence(items), anchor)
            }
            Event::MappingStart(anchor, tag) => {
                collection_tag(tag.as_deref(), "map", line)?;
                let mut entries = Vec::new();
                loop {
                    let (event, key_line) = self.required()?;
                    let (key, merge) = match event {
                        Event::MappingEnd => break,
                        Event::Scalar(key, style, anchor, tag) => {
                            let meaning = scalar(&key, style, tag.as_deref(), key_line)?;
                            if anchor > 0 {
                                self.anchors.insert(anchor, Node::Value(meaning.clone()));
                            }
                            let merge = style == ScalarStyle::Plain && key == "<<";
                            (Key { source: key.into_owned(), meaning }, merge)
                        }
                        Event::Alias(anchor) => match self.anchors.get(&anchor) {
                            Some(Node::Value(Value::String(key))) => (Key { source: key.clone(), meaning: Value::String(key.clone()) }, false),
                            _ => return Err(YamlError(format!("line {key_line}: a mapping key must be text"))),
                        },
                        _ => return Err(YamlError(format!("line {key_line}: a mapping key must be text"))),
                    };
                    let (event, line) = self.required()?;
                    entries.push(Entry { key, line: key_line, merge, value: self.node(event, line, depth + 1)? });
                }
                (Node::Mapping(entries), anchor)
            }
            other => return Err(YamlError(format!("line {line}: unexpected {other:?}"))),
        };
        if anchor > 0 {
            let (copy, size) = copy_node(&node);
            self.count(size)?;
            self.anchors.insert(anchor, copy);
        }
        Ok(node)
    }
}

/// A copy and the number of values in it.
fn copy_node(node: &Node) -> (Node, usize) {
    match node {
        Node::Value(value) => (Node::Value(value.clone()), 1),
        Node::Sequence(items) => {
            let mut size = 1;
            let items = items.iter().map(|item| { let (copy, count) = copy_node(item); size += count; copy }).collect();
            (Node::Sequence(items), size)
        }
        Node::Mapping(entries) => {
            let mut size = 1;
            let entries = entries.iter().map(|entry| {
                let (value, count) = copy_node(&entry.value);
                size += count + 1;
                Entry { key: entry.key.clone(), line: entry.line, merge: entry.merge, value }
            }).collect();
            (Node::Mapping(entries), size)
        }
    }
}

fn resolve(node: Node, depth: usize, keys: &mut Vec<KeyUse>) -> Result<Tree, YamlError> {
    match node {
        Node::Value(value) => Ok(Tree::Value(value)),
        Node::Sequence(items) => items.into_iter().map(|item| resolve(item, depth + 1, keys)).collect::<Result<_, _>>().map(Tree::Sequence),
        Node::Mapping(entries) => {
            let mut result = Entries::default();
            let mut own = Vec::new();
            // Merged keys come first and lose against the mapping's own keys.
            for entry in entries {
                if !entry.merge {
                    own.push(entry);
                    continue;
                }
                keys.push(KeyUse { key: entry.key, line: entry.line, depth, repeated: false, merge: true, text: None });
                let sources = match entry.value {
                    Node::Sequence(sources) => sources,
                    source => vec![source],
                };
                // The first of several sources wins.
                for source in sources.into_iter().rev() {
                    // The keys of a source are listed where it is written.
                    match resolve(source, depth, &mut Vec::new())? {
                        Tree::Mapping(source) => source.into_iter().for_each(|(key, value)| result.insert(key, value)),
                        _ => return Err(YamlError(format!("line {}: expected a mapping for merging", entry.line))),
                    }
                }
            }
            let mut seen = std::collections::HashSet::new();
            for entry in own {
                let repeated = !seen.insert(identity(&entry.key.meaning));
                let text = match &entry.value {
                    Node::Value(Value::String(text)) => Some(text.clone()),
                    _ => None,
                };
                keys.push(KeyUse { key: entry.key.clone(), line: entry.line, depth, repeated, merge: false, text });
                let value = resolve(entry.value, depth + 1, keys)?;
                result.insert(entry.key, value);
            }
            Ok(Tree::Mapping(result.entries))
        }
    }
}

/// The entries of a mapping in the order of their first appearance.
#[derive(Default)]
struct Entries {
    entries: Vec<(Key, Tree)>,
    /// Positions by [`identity`].
    positions: HashMap<String, usize>,
}

impl Entries {
    fn insert(&mut self, key: Key, value: Tree) {
        match self.positions.entry(identity(&key.meaning)) {
            std::collections::hash_map::Entry::Occupied(position) => self.entries[*position.get()].1 = value,
            std::collections::hash_map::Entry::Vacant(position) => {
                position.insert(self.entries.len());
                self.entries.push((key, value));
            }
        }
    }
}

/// Equal for keys that are the same key in Python: `1`, `1.0` and `true` are,
/// `1` and `"1"` are not.
fn identity(key: &Value) -> String {
    match key {
        Value::Bool(value) => u8::from(*value).to_string(),
        Value::Number(number) => match number.as_f64() {
            Some(value) if number.is_f64() && value.fract() == 0.0 && value.abs() < i64::MAX as f64 => (value as i64).to_string(),
            _ => number.to_string(),
        },
        _ => key.to_string(),
    }
}

/// A mapping or list may name its own kind; any other tag has no meaning here.
fn collection_tag(tag: Option<&Tag>, kind: &str, line: usize) -> Result<(), YamlError> {
    match tag {
        Some(tag) if !(tag.is_yaml_core_schema() && tag.suffix == kind) =>
            Err(YamlError(format!("line {line}: unsupported tag {}{}", tag.handle, tag.suffix))),
        _ => Ok(()),
    }
}

fn scalar(text: &str, style: ScalarStyle, tag: Option<&Tag>, line: usize) -> Result<Value, YamlError> {
    match tag {
        Some(tag) if tag.is_yaml_core_schema() => match tag.suffix.as_str() {
            "str" => return Ok(Value::String(text.into())),
            "null" | "bool" | "int" | "float" => {}
            other => return Err(YamlError(format!("line {line}: unsupported tag !!{other}"))),
        },
        // A lone `!` marks plain text.
        Some(tag) if tag.handle.is_empty() && tag.suffix == "!" => return Ok(Value::String(text.into())),
        Some(tag) => return Err(YamlError(format!("line {line}: unsupported tag {}{}", tag.handle, tag.suffix))),
        None if style != ScalarStyle::Plain => return Ok(Value::String(text.into())),
        None => {}
    }
    let value = plain(text).map_err(|reason| YamlError(format!("line {line}: {reason}")))?;
    match (tag.map(|tag| tag.suffix.as_str()), value) {
        (None, value) => Ok(value),
        (Some("null"), _) => Ok(Value::Null),
        (Some("float"), Value::Number(number)) => Ok(number.as_f64().map_or(Value::Null, Value::from)),
        (Some("int"), value @ Value::Number(_)) if !value.is_f64() => Ok(value),
        (Some("bool"), value @ Value::Bool(_)) => Ok(value),
        (Some(kind), _) => Err(YamlError(format!("line {line}: {text} is not a value of the tag !!{kind}"))),
    }
}

/// The YAML 1.1 meaning of an unquoted value. A date stays text.
fn plain(text: &str) -> Result<Value, String> {
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Ok(Value::Null),
        "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => return Ok(Value::Bool(true)),
        "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if !text.starts_with(|first: char| first.is_ascii_digit() || matches!(first, '+' | '-' | '.')) {
        return Ok(Value::String(text.into()));
    }
    if let Some(value) = integer(text)? {
        return Ok(Value::Number(value));
    }
    if let Some(value) = float(text) {
        // JSON has no infinity or NaN; no manifest field accepts them either.
        return Number::from_f64(value).map(Value::Number).ok_or_else(|| format!("{text} is not a finite number"));
    }
    Ok(Value::String(text.into()))
}

fn split_sign(text: &str) -> (bool, &str) {
    match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    }
}

fn only(text: &str, allowed: impl Fn(char) -> bool) -> bool {
    !text.is_empty() && text.chars().all(allowed)
}

/// Base 60 groups after the first: `[0-5]?[0-9]`.
fn is_sexagesimal_group(group: &str) -> bool {
    matches!(group.as_bytes(), [b'0'..=b'9'] | [b'0'..=b'5', b'0'..=b'9'])
}

fn integer(text: &str) -> Result<Option<Number>, String> {
    let (negative, digits) = split_sign(text);
    let grouped = |allowed: &'static str| move |character: char| character == '_' || allowed.contains(character);
    let (radix, body) = if let Some(body) = digits.strip_prefix("0b").filter(|body| only(body, grouped("01"))) {
        (2, body.replace('_', ""))
    } else if let Some(body) = digits.strip_prefix("0x").filter(|body| only(body, |c| c == '_' || c.is_ascii_hexdigit())) {
        (16, body.replace('_', ""))
    } else if digits == "0" {
        (10, "0".into())
    } else if digits.strip_prefix('0').is_some_and(|body| only(body, grouped("01234567"))) {
        (8, digits.replace('_', ""))
    } else if digits.starts_with(|first: char| ('1'..='9').contains(&first)) {
        let mut groups = digits.split(':');
        let first = groups.next().unwrap_or_default();
        if !only(first, grouped("0123456789")) || !groups.clone().all(is_sexagesimal_group) {
            return Ok(None);
        }
        if digits.contains(':') {
            let total = groups.try_fold(first.replace('_', "").parse::<i128>().ok(), |total: Option<i128>, group| {
                Some(total.and_then(|total| total.checked_mul(60)?.checked_add(group.parse().ok()?)))
            }).flatten();
            return number(total, negative, text).map(Some);
        }
        (10, first.replace('_', ""))
    } else {
        return Ok(None);
    };
    number(i128::from_str_radix(&body, radix).ok(), negative, text).map(Some)
}

fn number(value: Option<i128>, negative: bool, text: &str) -> Result<Number, String> {
    let value = value.map(|value| if negative { -value } else { value });
    value.and_then(|value| i64::try_from(value).map(Number::from).or_else(|_| u64::try_from(value).map(Number::from)).ok())
        .ok_or_else(|| format!("{text} is outside the 64-bit integer range"))
}

fn float(text: &str) -> Option<f64> {
    let (negative, body) = split_sign(text);
    let sign = if negative { -1.0 } else { 1.0 };
    if matches!(body, ".inf" | ".Inf" | ".INF") {
        return Some(sign * f64::INFINITY);
    }
    if matches!(text, ".nan" | ".NaN" | ".NAN") {
        return Some(f64::NAN);
    }
    let digits = |character: char| character == '_' || character.is_ascii_digit();
    if body.contains(':') {
        let (whole, fraction) = body.split_once('.')?;
        let mut groups = whole.split(':');
        let first = groups.next()?;
        if !first.starts_with(|c: char| c.is_ascii_digit()) || !only(first, digits)
            || !groups.clone().all(is_sexagesimal_group) || !fraction.chars().all(digits)
        {
            return None;
        }
        let mut value = first.replace('_', "").parse::<f64>().ok()?;
        for group in groups {
            value = value * 60.0 + group.parse::<f64>().ok()?;
        }
        return Some(sign * (value + format!("0.{}", fraction.replace('_', "")).parse::<f64>().ok()?));
    }
    // YAML 1.1 needs the point, and a sign in the exponent: `1e3` is text.
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (body, None),
    };
    if exponent.is_some_and(|exponent| !exponent.starts_with(['+', '-']) || !only(&exponent[1..], |c| c.is_ascii_digit())) {
        return None;
    }
    let (whole, fraction) = mantissa.split_once('.')?;
    let valid = if whole.is_empty() {
        // PyYAML reads `.5` as a number, but `+.5` and `-.5` as text.
        body == text && fraction.starts_with(|c: char| c.is_ascii_digit())
    } else {
        whole.starts_with(|c: char| c.is_ascii_digit()) && only(whole, digits)
    };
    if !valid || !fraction.chars().all(digits) {
        return None;
    }
    body.replace('_', "").parse::<f64>().ok().map(|value| sign * value)
}

/// The cases of a file in `sdk/testdata/parity`, which every SDK follows.
#[cfg(test)]
pub(crate) fn shared_cases(file: &str) -> Vec<Value> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/parity").join(file);
    match value(&std::fs::read_to_string(&path).unwrap()).unwrap() {
        Value::Object(mut document) => match document.remove("cases") {
            Some(Value::Array(cases)) => cases,
            _ => panic!("{file} has no cases"),
        },
        _ => panic!("{file} is not a mapping"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_values_follow_yaml_1_1() {
        for (text, expected) in [
            ("no", json!(false)), ("On", json!(true)), ("y", json!("y")), ("~", Value::Null), ("", Value::Null),
            ("010", json!(8)), ("08", json!("08")), ("0x1F", json!(31)), ("0b101", json!(5)), ("1_000", json!(1000)),
            ("1:30", json!(90)), ("-1:30", json!(-90)), ("1:75", json!("1:75")), ("+3", json!(3)), ("0", json!(0)),
            ("1.5", json!(1.5)), ("1.", json!(1.0)), (".5", json!(0.5)), ("+.5", json!("+.5")), ("-.5", json!("-.5")), ("._5", json!("._5")), ("1e3", json!("1e3")), ("1.0e+3", json!(1000.0)),
            ("1.0e3", json!("1.0e3")), ("-2.5", json!(-2.5)), ("1:30.5", json!(90.5)), ("-", json!("-")), (".", json!(".")),
            ("2026-12-24", json!("2026-12-24")), ("1.0.2", json!("1.0.2")), ("v1", json!("v1")), ("18446744073709551615", json!(u64::MAX)),
        ] {
            assert_eq!(plain(text), Ok(expected), "{text:?}");
        }
        for text in [".inf", "-.INF", ".nan", "99999999999999999999"] {
            assert!(plain(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn quotes_and_tags_make_text() {
        assert_eq!(value("{a: 'no', b: \"010\", c: !!str 3, d: no}").unwrap(), json!({"a": "no", "b": "010", "c": "3", "d": false}));
        assert!(value("a: !custom 1").is_err());
        assert_eq!(value("a: !!map {b: !!seq [1]}").unwrap(), json!({"a": {"b": [1]}}));
        assert!(value("a: !custom {b: 1}").is_err());
        assert!(value("a: !custom [1]").is_err());
        assert_eq!(value("[!!float 1, !!int '1', !!bool 'yes', !!null '']").unwrap(), json!([1.0, 1, true, null]));
        for text in ["!!int 1.5", "!!float x", "!!bool 1"] {
            assert!(value(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn texts_that_python_refuses_are_refused() {
        for text in ["a: <<", "a: [=]", "a: \u{1}", "a: \u{7f}"] {
            assert!(value(text).is_err(), "{text:?}");
        }
        assert_eq!(value("{a: '<<', =: \"=\", b: !!str =}").unwrap(), json!({"a": "<<", "=": "=", "b": "="}));
    }

    #[test]
    fn aliases_and_merges_work_as_in_python() {
        let text = "base: &base {a: 1, b: 2}\nother: &other {b: 3, c: 4}\none: {<<: *base, b: 9}\ntwo: {<<: [*base, *other]}\nlist: [*base]\n";
        let document = value(text).unwrap();
        assert_eq!(document["one"], json!({"a": 1, "b": 9}));
        assert_eq!(document["two"], json!({"a": 1, "b": 2, "c": 4}));
        assert_eq!(document["list"], json!([{"a": 1, "b": 2}]));
        assert!(value("a: {<<: 3}").is_err());
    }

    #[test]
    fn repeated_and_non_text_keys_are_reported() {
        let document = parse("a: 1\nb: {on: 2}\na: 3\n1: x\n'2': y\n").unwrap();
        assert_eq!(document.value, json!({"a": 3, "b": {"on": 2}, "1": "x", "2": "y"}));
        assert_eq!(document.duplicates, [DuplicateKey { key: "a".into(), line: 3 }]);
        assert_eq!(value("{1: a, 1.0: b, true: c, '1': d}").unwrap(), json!({"1": "d"}));
        assert_eq!(parse("{1: a, 1.0: b, true: c, '1': d}").unwrap().duplicates.len(), 2);
        assert_eq!(document.non_text_keys.iter().map(|key| key.key.as_str()).collect::<Vec<_>>(), ["on", "1"]);
    }

    #[test]
    fn a_tree_keeps_the_meaning_of_keys_and_lists_them() {
        let (tree, keys) = tree("on: 1\n'on': 2\non: 3\nnested: {<<: {a: 1}, b: 2, b: 3}\n").unwrap();
        let Tree::Mapping(entries) = tree else { panic!("not a mapping") };
        let read = entries.iter().map(|(key, value)| (key.meaning.clone(), value.clone())).collect::<Vec<_>>();
        assert_eq!(read[0], (json!(true), Tree::Value(json!(3))));
        assert_eq!(read[1], (json!("on"), Tree::Value(json!(2))));
        assert_eq!(entries[2].1.clone().into_json(&|key| key.source), json!({"a": 1, "b": 3}));
        let repeated = keys.iter().filter(|key| key.repeated).map(|key| (key.key.source.as_str(), key.line, key.depth)).collect::<Vec<_>>();
        assert_eq!(repeated, [("on", 3, 0), ("b", 4, 1)]);
        assert_eq!(keys.iter().filter(|key| key.merge).count(), 1);
    }

    #[test]
    fn hostile_documents_are_refused() {
        assert!(value(&"[".repeat(5000)).is_err());
        let mut bomb = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for level in 1..9 {
            let aliases = vec![format!("*a{}", level - 1); 10].join(", ");
            bomb.push_str(&format!("a{level}: &a{level} [{aliases}]\n"));
        }
        assert!(value(&bomb).unwrap_err().0.contains("expands to more than"));
        assert!(value("a: 1\n---\nb: 2\n").is_err());
        assert!(value("a: [1, 2").is_err());
        assert_eq!(value("").unwrap(), Value::Null);
        assert_eq!(value("# only a comment\n").unwrap(), Value::Null);
    }
}
