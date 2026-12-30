//! Text that an app or an agent gave, and what is unsafe to show in it.

/// Whether `c` changes the direction text is shown in: the Arabic letter
/// mark, the left-to-right and right-to-left marks, and the bidirectional
/// embeddings, overrides, and isolates.
pub fn changes_direction(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// `text` as a JSON string, escaping each control character and bidirectional
/// override as a JSON `\u` escape.
pub fn json_string(text: &str) -> String {
    let mut quoted = String::from('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if character.is_control() || changes_direction(character) => {
                quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_string_escapes_quotes_controls_and_what_changes_direction() {
        for (text, written) in [
            ("", r#""""#),
            ("Grüße 😀/", r#""Grüße 😀/""#),
            (r#"a"b\c"#, r#""a\"b\\c""#),
            (
                "\0\n\u{1f}\u{7f}\u{9f}",
                r#""\u0000\u000a\u001f\u007f\u009f""#,
            ),
            ("\u{61c}\u{200e}\u{200f}", r#""\u061c\u200e\u200f""#),
            ("\u{202a}\u{202e}", r#""\u202a\u202e""#),
            ("\u{2066}\u{2069}", r#""\u2066\u2069""#),
            // The characters beside each of those are text.
            (
                "\u{61b}\u{200d}\u{2010}\u{2029}\u{202f}\u{2065}\u{206a}",
                "\"\u{61b}\u{200d}\u{2010}\u{2029}\u{202f}\u{2065}\u{206a}\"",
            ),
        ] {
            assert_eq!(json_string(text), written);
        }
    }
}
