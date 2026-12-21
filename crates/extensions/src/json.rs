//! A JSON reader for what `ap` reads from a harness's publisher, such as a
//! GitHub release, for what an extension declares, such as its MCP servers,
//! and for what a program in the guest sends the built-in MCP server. It
//! reads RFC 8259 JSON into a [`Value`], and keeps a number as its text,
//! because nothing `ap` reads needs its value. [`text`] writes a [`Value`]
//! as JSON, [`line`] writes one on one line that the reader takes, and
//! [`string`] writes a JSON string.

/// A JSON value. An object keeps each of its members in order, even one
/// whose name came before, so that a reader can refuse it.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

/// How deeply arrays and objects may nest. GitHub's releases nest three
/// deep.
const MAX_DEPTH: usize = 64;

impl Value {
    /// The value of the first member named `name`, if this is an object
    /// that has one.
    pub fn get(&self, name: &str) -> Option<&Value> {
        match self {
            Value::Object(members) => members
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(values) => Some(values),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Value)]> {
        match self {
            Value::Object(members) => Some(members),
            _ => None,
        }
    }

    /// A key that appears twice in one object in this value, however deep,
    /// after the keys of the objects it is in, joined by `.`. An object's
    /// own comes before any in the objects inside it. [`MAX_DEPTH`] bounds
    /// how deep this goes.
    pub fn repeated(&self) -> Option<String> {
        match self {
            Value::Object(members) => match repeated(members) {
                Some(key) => Some(key.to_string()),
                None => (members.iter())
                    .find_map(|(key, value)| Some(format!("{key}.{}", value.repeated()?))),
            },
            Value::Array(values) => values.iter().find_map(Value::repeated),
            _ => None,
        }
    }
}

/// Why bytes aren't one JSON object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    TooLong,
    NotJson,
    NotObject,
}

/// Reads `bytes`, of which there may be no more than `max`, as one JSON
/// object. The bound comes first, so a file that is too long is never
/// parsed.
pub fn object(bytes: &[u8], max: usize) -> Result<Value, Refusal> {
    if bytes.len() > max {
        return Err(Refusal::TooLong);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| Refusal::NotJson)?;
    match parse(text).ok_or(Refusal::NotJson)? {
        value @ Value::Object(_) => Ok(value),
        _ => Err(Refusal::NotObject),
    }
}

/// The first name in `members` that appears twice, which JSON readers read
/// in different ways. [`Value::repeated`] looks in the objects inside them
/// too.
pub fn repeated(members: &[(String, Value)]) -> Option<&str> {
    let mut seen = std::collections::BTreeSet::new();
    members
        .iter()
        .map(|(name, _)| name.as_str())
        .find(|name| !seen.insert(*name))
}

/// How [`text`] lays out JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// On one line, with no space, as JavaScript's `JSON.stringify(value)`
    /// writes it.
    Compact,
    /// On one line, with a space after each `:` and `,`.
    Spaced,
    /// With each element and member on a line of its own, two spaces further
    /// in than the array or object it is in, as JavaScript's
    /// `JSON.stringify(value, null, 2)` writes it.
    Indented,
}

/// `value` as JSON, laid out as `layout` says, with each string written as
/// [`string`] writes it, and each number as its text.
pub fn text(value: &Value, layout: Layout) -> String {
    let mut text = String::new();
    write(&mut text, value, layout, 0);
    text
}

/// `value` as JSON on one line, as [`Layout::Compact`] lays it out, or
/// `None` if its arrays and objects nest deeper than [`parse`] reads. No line
/// ends inside it, because [`string`] escapes each control character and
/// bidirectional control.
pub fn line(value: &Value) -> Option<String> {
    within(value, MAX_DEPTH).then(|| text(value, Layout::Compact))
}

/// Whether the arrays and objects in `value` nest no more than `depth` deep.
/// It looks no deeper than that.
fn within(value: &Value, depth: usize) -> bool {
    match value {
        Value::Array(values) => depth > 0 && values.iter().all(|value| within(value, depth - 1)),
        Value::Object(members) => {
            depth > 0 && (members.iter()).all(|(_, value)| within(value, depth - 1))
        }
        _ => true,
    }
}

/// Writes `value`, which is `depth` levels in, at the end of `text`, as
/// [`text`] says.
fn write(text: &mut String, value: &Value, layout: Layout, depth: usize) {
    let (open, close, items): (_, _, Vec<(Option<&str>, &Value)>) = match value {
        Value::Null => return text.push_str("null"),
        Value::Bool(true) => return text.push_str("true"),
        Value::Bool(false) => return text.push_str("false"),
        Value::Number(number) => return text.push_str(number),
        Value::String(value) => return text.push_str(&string(value)),
        Value::Array(values) => ('[', ']', values.iter().map(|value| (None, value)).collect()),
        Value::Object(members) => (
            '{',
            '}',
            (members.iter())
                .map(|(name, value)| (Some(name.as_str()), value))
                .collect(),
        ),
    };
    let line = |text: &mut String, depth| {
        if layout == Layout::Indented {
            text.push('\n');
            text.extend(std::iter::repeat_n("  ", depth));
        }
    };
    text.push(open);
    for (at, (name, value)) in items.iter().enumerate() {
        if at > 0 {
            text.push_str(if layout == Layout::Spaced { ", " } else { "," });
        }
        line(text, depth + 1);
        if let Some(name) = name {
            text.push_str(&string(name));
            text.push_str(if layout == Layout::Compact { ":" } else { ": " });
        }
        write(text, value, layout, depth + 1);
    }
    if !items.is_empty() {
        line(text, depth);
    }
    text.push(close);
}

/// `text` as a JSON string, escaping each control character and bidirectional
/// override as a JSON `\u` escape.
pub fn string(text: &str) -> String {
    let mut quoted = String::from('"');
    for character in text.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            character if character.is_control() || agentfile::changes_direction(character) => {
                quoted.push_str(&format!("\\u{:04x}", u32::from(character)));
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// Reads `text` as one JSON value, or `None` if it isn't one.
pub fn parse(text: &str) -> Option<Value> {
    let mut reader = Reader {
        bytes: text.as_bytes(),
        at: 0,
    };
    let value = reader.value(0)?;
    reader.space();
    (reader.at == reader.bytes.len()).then_some(value)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        self.space();
        (self.peek() == Some(byte)).then(|| self.at += 1)
    }

    fn word(&mut self, word: &str, value: Value) -> Option<Value> {
        let end = self.at + word.len();
        (self.bytes.get(self.at..end) == Some(word.as_bytes())).then(|| {
            self.at = end;
            value
        })
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        self.space();
        match self.peek()? {
            b'n' => self.word("null", Value::Null),
            b't' => self.word("true", Value::Bool(true)),
            b'f' => self.word("false", Value::Bool(false)),
            b'"' => self.string().map(Value::String),
            b'[' if depth < MAX_DEPTH => {
                self.at += 1;
                let mut values = Vec::new();
                if self.eat(b']').is_some() {
                    return Some(Value::Array(values));
                }
                loop {
                    values.push(self.value(depth + 1)?);
                    if self.eat(b']').is_some() {
                        return Some(Value::Array(values));
                    }
                    self.eat(b',')?;
                }
            }
            b'{' if depth < MAX_DEPTH => {
                self.at += 1;
                let mut members: Vec<(String, Value)> = Vec::new();
                if self.eat(b'}').is_some() {
                    return Some(Value::Object(members));
                }
                loop {
                    self.space();
                    let name = self.string()?;
                    self.eat(b':')?;
                    let value = self.value(depth + 1)?;
                    members.push((name, value));
                    if self.eat(b'}').is_some() {
                        return Some(Value::Object(members));
                    }
                    self.eat(b',')?;
                }
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.at;
        let digits = |reader: &mut Self| {
            let from = reader.at;
            while matches!(reader.peek(), Some(b'0'..=b'9')) {
                reader.at += 1;
            }
            (reader.at > from).then_some(())
        };
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        match self.peek()? {
            b'0' => self.at += 1,
            _ => digits(self)?,
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            digits(self)?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            digits(self)?;
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
        Some(Value::Number(text.to_string()))
    }

    /// A string, from its opening quote.
    fn string(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.at += 1;
        let mut text = Vec::new();
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'"' => return String::from_utf8(text).ok(),
                b'\\' => {
                    let escaped = self.peek()?;
                    self.at += 1;
                    let c = match escaped {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode()?,
                        _ => return None,
                    };
                    text.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                0..=0x1f => return None,
                _ => text.push(byte),
            }
        }
    }

    /// The character of a `\u` escape, after the `u`, with the low half of a
    /// surrogate pair if it starts one.
    fn unicode(&mut self) -> Option<char> {
        let high = self.hex4()?;
        if !(0xd800..0xdc00).contains(&high) {
            return char::from_u32(high);
        }
        if self.bytes.get(self.at..self.at + 2)? != b"\\u" {
            return None;
        }
        self.at += 2;
        let low = self.hex4()?;
        if !(0xdc00..0xe000).contains(&low) {
            return None;
        }
        char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00))
    }

    fn hex4(&mut self) -> Option<u32> {
        let hex = std::str::from_utf8(self.bytes.get(self.at..self.at + 4)?).ok()?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.at += 4;
        u32::from_str_radix(hex, 16).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_release() {
        let text = r#"{
  "tag_name": "rust-v0.169.0",
  "prerelease": false,
  "id": 12345,
  "body": "Fixes \"quotes\", \\ and \u00e9 \ud83d\ude00\n",
  "assets": [
    { "name": "a.zst", "size": 1.5e3, "digest": null },
    { "name": "codex.zst", "digest": "sha256:00ff" }
  ]
}"#;
        let release = parse(text).unwrap();
        assert_eq!(
            release.get("tag_name").unwrap().as_str(),
            Some("rust-v0.169.0")
        );
        assert_eq!(release.get("prerelease"), Some(&Value::Bool(false)));
        assert_eq!(release.get("id"), Some(&Value::Number("12345".into())));
        assert_eq!(
            release.get("body").unwrap().as_str(),
            Some("Fixes \"quotes\", \\ and \u{e9} \u{1f600}\n")
        );
        let assets = release.get("assets").unwrap().as_array().unwrap();
        assert_eq!(assets[0].get("digest"), Some(&Value::Null));
        assert_eq!(
            assets[1].get("digest").unwrap().as_str(),
            Some("sha256:00ff")
        );
    }

    #[test]
    fn a_repeated_name_is_kept_and_get_finds_the_first() {
        let value = parse(r#"{"a": "one", "b": null, "a": "two"}"#).unwrap();
        assert_eq!(value.get("a").unwrap().as_str(), Some("one"));
        let names: Vec<&str> = (value.as_object().unwrap().iter())
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "a"]);
    }

    #[test]
    fn refuses_what_is_not_json() {
        for text in [
            "",
            "{",
            "[1,]",
            "{\"a\" 1}",
            "{\"a\":1,}",
            "\"open",
            "\"a\u{1}\"",
            "\"\\x\"",
            "\"\\ud800\"",
            "\"\\ud800\\u0041\"",
            "01",
            "1.",
            "-",
            "tru",
            "{} {}",
            "{'a': 1}",
        ] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    /// Node's `JSON.stringify` writes the compact and indented texts of the
    /// value without its last member, whose name repeats one before it.
    #[test]
    fn writes_a_value_in_each_layout() {
        let read =
            r#"{"a": [1, "x\"y", null, false], "b": {}, "c": [], "d": {"e": true}, "a": -0.5e3}"#;
        let value = parse(read).unwrap();
        assert_eq!(
            text(&value, Layout::Compact),
            r#"{"a":[1,"x\"y",null,false],"b":{},"c":[],"d":{"e":true},"a":-0.5e3}"#
        );
        assert_eq!(text(&value, Layout::Spaced), read);
        assert_eq!(
            text(&value, Layout::Indented),
            "{\n  \"a\": [\n    1,\n    \"x\\\"y\",\n    null,\n    false\n  ],\n  \
             \"b\": {},\n  \"c\": [],\n  \"d\": {\n    \"e\": true\n  },\n  \"a\": -0.5e3\n}"
        );
    }

    #[test]
    fn refuses_nesting_past_the_limit() {
        let deep = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
        assert!(parse(&deep(MAX_DEPTH)).is_some());
        assert_eq!(parse(&deep(MAX_DEPTH + 1)), None);
    }

    /// A value of `depth` arrays and objects, one inside the next, with an
    /// array outermost, and text that has line ends in the innermost. The
    /// innermost is an array if `depth` is odd, and an object if it is even.
    fn nested(depth: usize) -> Value {
        let text = Value::String("one\ntwo\r\u{85}\u{2028}three".to_string());
        (0..depth).fold(text, |inner, level| match (depth - level) % 2 {
            0 => Value::Object(vec![("a\nb".to_string(), inner)]),
            _ => Value::Array(vec![Value::Null, inner]),
        })
    }

    /// The reader takes what [`line`] writes, which ends no line, and
    /// [`line`] refuses what nests deeper than the reader takes, whether
    /// the array or object past the limit is the first or a later one.
    #[test]
    fn writes_one_line_that_the_reader_takes() {
        let value = nested(MAX_DEPTH);
        let written = line(&value).unwrap();
        assert!(!written.contains(['\n', '\r', '\u{85}']), "{written}");
        assert_eq!(written, text(&value, Layout::Compact));
        assert_eq!(parse(&written), Some(value));
        let member = |name: &str, value| (name.to_string(), value);
        for deeper in [
            nested(MAX_DEPTH + 1),
            Value::Array(vec![nested(MAX_DEPTH - 1), nested(MAX_DEPTH)]),
            Value::Object(vec![
                member("a", nested(MAX_DEPTH - 1)),
                member("b", nested(MAX_DEPTH)),
            ]),
        ] {
            assert_eq!(parse(&text(&deeper, Layout::Compact)), None);
            assert_eq!(line(&deeper), None);
        }
    }

    #[test]
    fn escapes_control_characters_and_bidirectional_overrides_as_unicode() {
        let mut all = String::new();
        for ch in ('\u{0000}'..='\u{001f}')
            .chain('\u{007f}'..='\u{009f}')
            .chain(['\u{061c}', '\u{200e}', '\u{200f}'])
            .chain('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
        {
            all.push(ch);
        }
        let encoded = string(&all);
        for ch in encoded.chars() {
            assert!(
                !ch.is_control() && !agentfile::changes_direction(ch),
                "raw control or bidi char U+{:04X} in {encoded}",
                u32::from(ch)
            );
        }
        assert!(encoded.contains(r"\u001b"), "{encoded}");
        assert!(encoded.contains(r"\u061c"), "{encoded}");
        assert!(encoded.contains(r"\u200e"), "{encoded}");
        assert!(encoded.contains(r"\u200f"), "{encoded}");
        assert!(encoded.contains(r"\u202e"), "{encoded}");
        assert!(encoded.contains(r"\u2066"), "{encoded}");
        assert!(encoded.contains(r"\u2069"), "{encoded}");
        assert_eq!(parse(&encoded), Some(Value::String(all)));
    }
}
