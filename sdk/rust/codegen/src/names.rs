//! Rust identifiers for dictionary names.

/// Every reserved word of the editions up to 2024 that can be a raw identifier.
const KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "do", "dyn", "else", "enum",
    "extern", "false", "final", "fn", "for", "gen", "if", "impl", "in", "let", "loop", "macro", "match", "mod", "move",
    "mut", "override", "priv", "pub", "ref", "return", "static", "struct", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// The identifier of a dictionary name.
///
/// A keyword becomes a raw identifier (`r#type`). Characters that Rust does not
/// allow become `_`, and a leading digit gets a `_` in front. The few words
/// that cannot be raw identifiers get a `_` at the end.
pub(crate) fn identifier(name: &str) -> String {
    let mut text: String =
        name.chars().map(|character| if unicode_ident::is_xid_continue(character) { character } else { '_' }).collect();
    if !text.starts_with(|first| first == '_' || unicode_ident::is_xid_start(first)) {
        text.insert(0, '_');
    }
    if matches!(text.as_str(), "_" | "self" | "Self" | "super" | "crate") {
        text.push('_');
    }
    if KEYWORDS.contains(&text.as_str()) {
        text.insert_str(0, "r#");
    }
    text
}

/// Whether the identifier shows the dictionary name unchanged.
pub(crate) fn is_same(identifier: &str, name: &str) -> bool {
    identifier.strip_prefix("r#").unwrap_or(identifier) == name
}

/// `move_to.start` becomes `MoveToStart`, as the other SDKs and the runtime
/// name the arguments message of an endpoint.
pub(crate) fn pascal_case(text: &str) -> String {
    let words = text.split(|character: char| !character.is_alphanumeric()).filter(|word| !word.is_empty());
    let joined: String = words
        .map(|word| {
            let mut characters = word.chars();
            let first = characters.next().into_iter().flat_map(char::to_uppercase);
            first.chain(characters).collect::<String>()
        })
        .collect();
    if joined.is_empty() { "Endpoint".into() } else { joined }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_name_becomes_a_valid_identifier() {
        for (name, expected) in [
            ("speed", "speed"), ("type", "r#type"), ("gen", "r#gen"), ("self", "self_"), ("Self", "Self_"),
            ("crate", "crate_"), ("_", "__"), ("max-speed", "max_speed"), ("3d", "_3d"), ("a b", "a_b"),
            ("\u{c704}\u{ce58}", "\u{c704}\u{ce58}"), ("", "__"), ("-", "__"),
        ] {
            assert_eq!(identifier(name), expected, "{name:?}");
        }
        assert!(is_same("r#type", "type") && !is_same("_3d", "3d") && !is_same("self_", "self"));
    }

    #[test]
    fn endpoint_names_become_type_names() {
        for (name, expected) in
            [("move", "Move"), ("move_to.start", "MoveToStart"), ("jogXy-2", "JogXy2"), ("//", "Endpoint")]
        {
            assert_eq!(pascal_case(name), expected, "{name:?}");
        }
    }
}
