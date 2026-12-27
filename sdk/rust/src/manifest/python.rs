//! What Python makes of a YAML value: its truth, text and number.
//!
//! The Python loader accepts any value where it wants text and converts it, so
//! `name: 3` is the name `3` and `name: no` is a missing name. Error messages
//! quote values the way Python prints them.
use serde_json::{Number, Value};

use super::contracts::SpecError;
use crate::yaml::{Key, Tree};

/// The entries of a mapping.
pub(super) type Mapping = [(Key, Tree)];

/// `mapping.get(name)`. Only a text key matches a name.
pub(super) fn get<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a Tree> {
    mapping.iter().find(|(key, _)| key.meaning.as_str() == Some(name)).map(|(_, value)| value)
}

/// `mapping.get(name)` where a missing value and `null` are alike.
pub(super) fn present<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a Tree> {
    get(mapping, name).filter(|value| !matches!(value, Tree::Value(Value::Null)))
}

/// `mapping.get(name) or None`: the value unless it is missing or false.
pub(super) fn get_true<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a Tree> {
    get(mapping, name).filter(|value| truthy(value))
}

/// `bool(mapping.get(name, default))`.
pub(super) fn flag(mapping: &Mapping, name: &str, default: bool) -> bool {
    get(mapping, name).map_or(default, truthy)
}

pub(super) fn as_mapping(value: &Tree) -> Option<&Mapping> {
    match value {
        Tree::Mapping(entries) => Some(entries),
        _ => None,
    }
}

pub(super) fn as_text(value: &Tree) -> Option<&str> {
    match value {
        Tree::Value(Value::String(text)) => Some(text),
        _ => None,
    }
}

/// `bool(value)`.
pub(super) fn truthy(value: &Tree) -> bool {
    match value {
        Tree::Value(value) => truthy_value(value),
        Tree::Sequence(items) => !items.is_empty(),
        Tree::Mapping(entries) => !entries.is_empty(),
    }
}

fn truthy_value(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(entries) => !entries.is_empty(),
    }
}

/// `str.strip()`. Python also counts the separators U+001C to U+001F as space.
pub(super) fn strip(text: &str) -> &str {
    text.trim_matches(|character: char| character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character))
}

/// `str(mapping.get(name) or "").strip()`, the usual way to read a text field.
pub(super) fn text_field(mapping: &Mapping, name: &str) -> String {
    get_true(mapping, name).map(stripped).unwrap_or_default()
}

/// `str(mapping.get(name) or default).strip()`.
pub(super) fn text_field_or(mapping: &Mapping, name: &str, default: &str) -> String {
    get_true(mapping, name).map_or_else(|| default.to_string(), stripped)
}

/// `str(key or "").strip()`.
pub(super) fn key_text(key: &Key) -> String {
    if truthy_value(&key.meaning) { strip(&text_of_value(&key.meaning)).to_string() } else { String::new() }
}

/// `str(value).strip()`.
pub(super) fn stripped(value: &Tree) -> String {
    strip(&text(value)).to_string()
}

/// `str(value)`.
pub(super) fn text(value: &Tree) -> String {
    match value {
        Tree::Value(value) => text_of_value(value),
        other => repr(other),
    }
}

/// `str(key)`.
pub(super) fn text_of_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => repr_value(other),
    }
}

/// `repr(value)`.
pub(super) fn repr(value: &Tree) -> String {
    match value {
        Tree::Value(value) => repr_value(value),
        Tree::Sequence(items) => format!("[{}]", items.iter().map(repr).collect::<Vec<_>>().join(", ")),
        Tree::Mapping(entries) => format!("{{{}}}", entries.iter()
            .map(|(key, value)| format!("{}: {}", repr_value(&key.meaning), repr(value))).collect::<Vec<_>>().join(", ")),
    }
}

pub(super) fn repr_value(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => repr_number(number),
        Value::String(text) => repr_text(text),
        Value::Array(items) => format!("[{}]", items.iter().map(repr_value).collect::<Vec<_>>().join(", ")),
        Value::Object(entries) => format!("{{{}}}", entries.iter()
            .map(|(key, value)| format!("{}: {}", repr_text(key), repr_value(value))).collect::<Vec<_>>().join(", ")),
    }
}

/// `repr` of a tuple of texts.
pub(super) fn repr_tuple(items: &[&str]) -> String {
    let items = items.iter().map(|item| repr_text(item)).collect::<Vec<_>>();
    match items.as_slice() {
        [only] => format!("({only},)"),
        items => format!("({})", items.join(", ")),
    }
}

/// `repr` of a list of texts.
pub(super) fn repr_list(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|item| repr_text(item)).collect::<Vec<_>>().join(", "))
}

/// `repr` of a text: single quotes unless only double quotes avoid an escape.
pub(super) fn repr_text(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut result = String::from(quote);
    for character in text.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            character if character == quote => result.extend(['\\', character]),
            character if is_printable(character) => result.push(character),
            character => result.push_str(&match u32::from(character) {
                code @ 0..=0xff => format!("\\x{code:02x}"),
                code @ 0x100..=0xffff => format!("\\u{code:04x}"),
                code => format!("\\U{code:08x}"),
            }),
        }
    }
    result.push(quote);
    result
}

/// `str.isprintable()`. The standard library escapes the same characters, and
/// combining marks only at the start of a text.
fn is_printable(character: char) -> bool {
    let text = String::from_iter(['a', character]);
    let mut escaped = text.escape_debug().skip(1);
    escaped.next() == Some(character) || matches!(character, '\'' | '"')
}

fn repr_number(number: &Number) -> String {
    match number.as_f64() {
        Some(value) if number.is_f64() => repr_float(value),
        _ => number.to_string(),
    }
}

/// `repr` of a float: the shortest digits, with an exponent outside 1e-4 to 1e16.
pub(super) fn repr_float(value: f64) -> String {
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else { return scientific };
    let exponent: i32 = exponent.parse().unwrap_or_default();
    if (-4..16).contains(&exponent) {
        let plain = value.to_string();
        return if plain.contains('.') { plain } else { plain + ".0" };
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exponent.abs())
}

/// The items Python iterates over: a list's items, a mapping's keys, a text's
/// characters. `None` for a value that cannot be iterated.
pub(super) fn iterate(value: &Tree) -> Option<Vec<Tree>> {
    match value {
        Tree::Sequence(items) => Some(items.clone()),
        Tree::Mapping(entries) => Some(entries.iter().map(|(key, _)| Tree::Value(key.meaning.clone())).collect()),
        Tree::Value(Value::String(text)) => Some(text.chars().map(|character| Tree::Value(character.to_string().into())).collect()),
        Tree::Value(_) => None,
    }
}

/// `type(value).__name__`.
pub(super) fn type_name(value: &Tree) -> &'static str {
    match value {
        Tree::Value(Value::Null) => "NoneType",
        Tree::Value(Value::Bool(_)) => "bool",
        Tree::Value(Value::Number(number)) if number.is_f64() => "float",
        Tree::Value(Value::Number(_)) => "int",
        Tree::Value(Value::String(_)) => "str",
        Tree::Value(Value::Array(_)) | Tree::Sequence(_) => "list",
        Tree::Value(Value::Object(_)) | Tree::Mapping(_) => "dict",
    }
}

/// `value == number`: `true` and `1.0` equal 1.
pub(super) fn equals_int(value: Option<&Tree>, number: i64) -> bool {
    match value {
        Some(Tree::Value(Value::Bool(value))) => i64::from(*value) == number,
        Some(Tree::Value(Value::Number(value))) => value.as_i64() == Some(number) || value.as_f64() == Some(number as f64),
        _ => false,
    }
}

/// `int(mapping.get("version") or 1)`, with Python's own error texts.
pub(super) fn version(mapping: &Mapping) -> Result<i64, SpecError> {
    get_true(mapping, "version").map_or(Ok(1), integer)
}

fn integer(value: &Tree) -> Result<i64, SpecError> {
    let outside = || SpecError::Value(format!("the number {} is outside the 64-bit integer range", text(value)));
    match value {
        Tree::Value(Value::Bool(value)) => Ok(i64::from(*value)),
        Tree::Value(Value::Number(number)) if number.is_f64() => {
            let whole = number.as_f64().unwrap_or(f64::NAN).trunc();
            // Both bounds are exact powers of two.
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&whole) { Ok(whole as i64) } else { Err(outside()) }
        }
        Tree::Value(Value::Number(number)) => number.as_i64().ok_or_else(outside),
        Tree::Value(Value::String(source)) => {
            let digits = without_separators(strip(source));
            let is_number = digits.as_deref().is_some_and(|digits| {
                let digits = digits.strip_prefix(['+', '-']).unwrap_or(digits);
                !digits.is_empty() && digits.chars().all(|digit| digit.is_ascii_digit())
            });
            match digits.filter(|_| is_number) {
                Some(digits) => digits.parse().map_err(|_| outside()),
                None => Err(SpecError::Value(format!("invalid literal for int() with base 10: {}", repr_text(source)))),
            }
        }
        other => Err(SpecError::Other(format!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'", type_name(other)))),
    }
}

/// `float(value)`, or `None` where Python raises an error.
pub(super) fn float(value: &Tree) -> Option<f64> {
    match value {
        Tree::Value(Value::Bool(value)) => Some(f64::from(u8::from(*value))),
        Tree::Value(Value::Number(number)) => number.as_f64(),
        Tree::Value(Value::String(text)) => without_separators(strip(text))?.parse().ok(),
        _ => None,
    }
}

/// The text without `_` between digits. `None` if one stands elsewhere.
fn without_separators(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |position: Option<usize>| position.and_then(|position| bytes.get(position)).is_some_and(u8::is_ascii_digit);
    let separates = |position: usize| digit(position.checked_sub(1)) && digit(Some(position + 1));
    text.match_indices('_').all(|(position, _)| separates(position)).then(|| text.replace('_', ""))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tree(text: &str) -> Tree {
        crate::yaml::tree(text).unwrap().0
    }

    #[test]
    fn values_print_as_in_python() {
        for (yaml, expected) in [
            ("no", "False"), ("~", "None"), ("3", "3"), ("1.0", "1.0"), ("1.0e+16", "1e+16"), ("1.5e+300", "1.5e+300"),
            ("123456789012345.0", "123456789012345.0"), ("0.0001", "0.0001"), ("0.00001", "1e-05"), ("0.000012", "1.2e-05"), ("-0.0", "-0.0"),
            ("[a, 1, {b: null, 2: c}]", "['a', 1, {'b': None, 2: 'c'}]"), ("it's", "it's"), ("[\"it's\"]", "[\"it's\"]"),
        ] {
            assert_eq!(text(&tree(yaml)), expected, "{yaml}");
        }
        for (value, expected) in [
            ("both ' and \"", r#"'both \' and "'"#), ("a\\b\n\t\r", r"'a\\b\n\t\r'"), ("\u{7f}\u{85}\u{a0}", r"'\x7f\x85\xa0'"),
            ("\u{200b}\u{e000}\u{1f600}\u{e0001}", "'\\u200b\\ue000\u{1f600}\\U000e0001'"), ("한글 e\u{301}", "'한글 e\u{301}'"),
        ] {
            assert_eq!(repr_text(value), expected);
        }
        assert_eq!(repr_tuple(&["a"]), "('a',)");
    }

    #[test]
    fn numbers_convert_as_in_python() {
        for (yaml, expected) in [("{}", 1), ("{version: 0}", 1), ("{version: 2.9}", 2), ("{version: ' +1_0 '}", 10), ("{version: yes}", 1)] {
            assert_eq!(version(as_mapping(&tree(yaml)).unwrap()).unwrap(), expected, "{yaml}");
        }
        for (yaml, expected) in [
            ("{version: '1.0'}", "invalid literal for int() with base 10: '1.0'"), ("{version: _1}", "invalid literal for int() with base 10: '_1'"),
            ("{version: [1]}", "int() argument must be a string, a bytes-like object or a real number, not 'list'"),
        ] {
            assert_eq!(version(as_mapping(&tree(yaml)).unwrap()).unwrap_err().to_string(), expected, "{yaml}");
        }
        for (yaml, expected) in [("yes", Some(1.0)), ("1e3", Some(1000.0)), ("'1_0.5'", Some(10.5)), ("'1__0'", None), ("a", None), ("~", None), ("[1]", None)] {
            assert_eq!(float(&tree(yaml)), expected, "{yaml}");
        }
    }

    #[test]
    fn a_key_is_read_by_its_meaning() {
        let document = tree("{no: 1, 'no': 2, on: 3, 010: 5, ~: 6}");
        let entries = as_mapping(&document).unwrap();
        assert_eq!(entries.iter().map(|(key, _)| key_text(key)).collect::<Vec<_>>(), ["", "no", "True", "8", ""]);
        assert_eq!(get(entries, "no"), Some(&Tree::Value(json!(2))));
        assert_eq!(get(entries, "on"), None);
    }
}
