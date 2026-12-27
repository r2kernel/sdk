//! Descriptions as documentation comments.
//!
//! A description is plain text that may contain `code`. Everything else that
//! Markdown or rustdoc would read as markup is escaped, so that a description
//! can neither break the documentation build nor add an example to it.

/// The comment lines of a description, without the leading `///`.
pub(crate) fn lines(description: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let source: Vec<&str> = description.lines().map(str::trim).collect();
    for paragraph in source.split(|line| line.is_empty()).filter(|lines| !lines.is_empty()) {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let mut line = String::new();
        for word in words(&paragraph.join(" ")) {
            if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
                lines.push(std::mem::take(&mut line));
            }
            if line.is_empty() {
                line = line_start(word);
            } else {
                line.push(' ');
                line.push_str(&word);
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines
}

/// Escapes a first word that would start a list, a heading or a rule.
fn line_start(word: String) -> String {
    let number = word.trim_end_matches(['.', ')']);
    if word.chars().all(|character| "-+=#".contains(character)) {
        format!("\\{word}")
    } else if number.len() + 1 == word.len() && number.chars().all(|character| character.is_ascii_digit()) {
        format!("{number}\\{}", &word[number.len()..])
    } else {
        word
    }
}

/// The escaped words of one paragraph. A code span is never divided.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut previous = ' ';
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        let mut taken = character.len_utf8();
        let next = rest[taken..].chars().next().unwrap_or(' ');
        if character.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else if let Some(length) = code_span(rest) {
            taken = length;
            word.push_str(&visible(&rest[..length]));
        } else if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest.find(|c: char| c.is_whitespace() || "<>`".contains(c)).unwrap_or(rest.len());
            taken = rest[..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '!', '?', '\'', '"']).len();
            word.push_str(&format!("<{}>", visible(&rest[..taken])));
        } else {
            let special = match character {
                '\\' | '`' | '*' | '[' | ']' | '<' | '>' | '|' | '~' => true,
                // Inside a name such as `session_id` it has no meaning.
                '_' => !(previous.is_alphanumeric() && next.is_alphanumeric()),
                '&' => next.is_alphanumeric() || next == '#',
                _ => false,
            };
            if special {
                word.push('\\');
            }
            word.push_str(&visible(&rest[..taken]));
        }
        previous = rest[..taken].chars().next_back().unwrap_or(' ');
        rest = &rest[taken..];
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// The length of the code span at the start of `text`, if one starts there.
fn code_span(text: &str) -> Option<usize> {
    let end = text.strip_prefix('`')?.find('`')? + 1;
    (end > 1 && !text[end + 1..].starts_with('`')).then_some(end + 1)
}

/// Without control and text direction characters, which the compiler refuses in
/// comments.
fn visible(text: &str) -> String {
    let hidden = |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars().filter(|character| !hidden(*character)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_is_escaped_and_code_is_kept() {
        for (text, expected) in [
            ("Range [0, 2*pi).", r"Range \[0, 2\*pi)."),
            ("Use `vector<T>` for <T> & co", r"Use `vector<T>` for \<T\> & co"),
            ("session_id is kept, _this_ too", r"session_id is kept, \_this\_ too"),
            ("a ` b ``` c", r"a \` b \`\`\` c"),
            ("see https://example.com/a_b.", "see <https://example.com/a_b>."),
            ("&lt; x|y ~~z~~", r"\&lt; x\|y \~\~z\~\~"),
            ("- item", r"\- item"),
            ("1. first", r"1\. first"),
            ("-5 to +5", "-5 to +5"),
            ("a\u{202e}b\u{7}", "ab"),
        ] {
            assert_eq!(lines(text, 80), [expected], "{text:?}");
        }
    }

    #[test]
    fn text_is_wrapped_and_paragraphs_are_kept() {
        assert_eq!(lines("one two three\nfour\n\n    five six", 9), ["one two", "three", "four", "", "five six"]);
        assert_eq!(lines("between 0 and 1. The end", 13), ["between 0 and", r"1\. The end"]);
        assert!(lines(" \n", 80).is_empty());
    }
}
