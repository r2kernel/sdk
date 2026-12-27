//! The hashes by which two packages compare an Action.
//!
//! They must equal the hashes of the Python SDK: SHA-256 of the text that
//! Python's `json.dumps` writes with sorted keys.
use serde_json::Value;

use super::python::repr_float;

/// The JSON style of a hash.
#[derive(Clone, Copy)]
pub(super) enum Style {
    /// Without spaces, and with text as it is.
    Compact,
    /// Python's default: spaces after separators, and ASCII only.
    Default,
}

/// The SHA-256 of `value` as sorted JSON, in hexadecimal digits.
pub(super) fn json_hash(value: &Value, style: Style) -> String {
    let mut text = String::new();
    write_json(value, style, &mut text);
    sha256(text.as_bytes()).iter().map(|word| format!("{word:08x}")).collect()
}

fn write_json(value: &Value, style: Style, output: &mut String) {
    let (item_separator, key_separator) = match style {
        Style::Compact => (",", ":"),
        Style::Default => (", ", ": "),
    };
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(value) if number.is_f64() => output.push_str(&repr_float(value)),
            _ => output.push_str(&number.to_string()),
        },
        Value::String(text) => write_text(text, style, output),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                output.push_str(if index > 0 { item_separator } else { "" });
                write_json(item, style, output);
            }
            output.push(']');
        }
        Value::Object(entries) => {
            let mut entries = entries.iter().collect::<Vec<_>>();
            entries.sort_by_key(|(key, _)| *key);
            output.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                output.push_str(if index > 0 { item_separator } else { "" });
                write_text(key, style, output);
                output.push_str(key_separator);
                write_json(item, style, output);
            }
            output.push('}');
        }
        Value::Null | Value::Bool(_) => output.push_str(&value.to_string()),
    }
}

fn write_text(text: &str, style: Style, output: &mut String) {
    output.push('"');
    for character in text.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{8}' => output.push_str("\\b"),
            '\u{c}' => output.push_str("\\f"),
            character if character < ' ' || matches!(style, Style::Default) && !matches!(character, ' '..='~') =>
                character.encode_utf16(&mut [0; 2]).iter().for_each(|unit| output.push_str(&format!("\\u{unit:04x}"))),
            character => output.push(character),
        }
    }
    output.push('"');
}

const ROUND_CONSTANTS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 as in FIPS 180-4. The crate has no other use for a hash.
fn sha256(message: &[u8]) -> [u32; 8] {
    let mut state = [0x6a09e667_u32, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut padded = message.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&(message.len() as u64 * 8).to_be_bytes());
    for block in padded.chunks_exact(64) {
        compress(&mut state, block);
    }
    state
}

fn compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0_u32; 64];
    for (word, bytes) in schedule.iter_mut().zip(block.chunks_exact(4)) {
        *word = bytes.iter().fold(0, |word, byte| word << 8 | u32::from(*byte));
    }
    for index in 16..64 {
        let (early, late) = (schedule[index - 15], schedule[index - 2]);
        let early = early.rotate_right(7) ^ early.rotate_right(18) ^ early >> 3;
        let late = late.rotate_right(17) ^ late.rotate_right(19) ^ late >> 10;
        schedule[index] = schedule[index - 16].wrapping_add(early).wrapping_add(schedule[index - 7]).wrapping_add(late);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (constant, word) in ROUND_CONSTANTS.iter().zip(schedule) {
        let mixed = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let first = h.wrapping_add(mixed).wrapping_add(e & f ^ !e & g).wrapping_add(*constant).wrapping_add(word);
        let mixed = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let second = mixed.wrapping_add(a & b ^ a & c ^ b & c);
        (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(first), c, b, a, first.wrapping_add(second));
    }
    for (word, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hex(message: &[u8]) -> String {
        sha256(message).iter().map(|word| format!("{word:08x}")).collect()
    }

    #[test]
    fn sha256_matches_known_digests() {
        // FIPS 180-4 examples and lengths around the padding limits.
        for (message, expected) in [
            (b"".to_vec(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (b"abc".to_vec(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq".to_vec(), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"),
            (vec![b'a'; 1_000_000], "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"),
        ] {
            assert_eq!(hex(&message), expected);
        }
    }

    #[test]
    fn json_is_written_as_in_python() {
        let value = json!({"b": [1, 1.0, true, null], "a": "é\"\\\n\u{1}\u{1f600}\u{7f}"});
        let mut compact = String::new();
        write_json(&value, Style::Compact, &mut compact);
        assert_eq!(compact, "{\"a\":\"é\\\"\\\\\\n\\u0001\u{1f600}\u{7f}\",\"b\":[1,1.0,true,null]}");
        let mut default = String::new();
        write_json(&value, Style::Default, &mut default);
        assert_eq!(default, "{\"a\": \"\\u00e9\\\"\\\\\\n\\u0001\\ud83d\\ude00\\u007f\", \"b\": [1, 1.0, true, null]}");
    }
}
