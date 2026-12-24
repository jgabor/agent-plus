//! Shared Rust tokenizer, attribute parser, and module resolver for `score`
//! and `gate`.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident(String),
    RawIdent(String),
    String(String),
    ByteString(String),
    Punct(char),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
}

impl Token {
    /// Whether this token is a non-raw identifier equal to `word` (for
    /// keywords and built-in attribute names, which `r#...` never matches).
    pub fn is_keyword(&self, word: &str) -> bool {
        matches!(&self.kind, TokenKind::Ident(s) if s == word)
    }

    /// The identifier name of a plain or raw identifier (`r#ident` yields
    /// `"ident"`).
    pub fn ident_name(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::Ident(s) | TokenKind::RawIdent(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The decoded text of a string or raw string literal (`"..."`, `r"..."`).
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The decoded text of any string-like literal (normal, raw, byte, or C).
    pub fn as_text(&self) -> Option<&str> {
        match &self.kind {
            TokenKind::String(s) | TokenKind::ByteString(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn is_punct(&self, ch: char) -> bool {
        self.kind == TokenKind::Punct(ch)
    }
}

fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_ident_continue(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn lex_ident(source: &str, start: usize) -> (&str, usize) {
    let mut end = start;
    for ch in source[start..].chars() {
        if is_ident_continue(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    (&source[start..end], end)
}

fn try_raw_string<'a>(source: &'a str, start: usize, line: &mut usize) -> Option<(&'a str, usize)> {
    let bytes = source.as_bytes();
    let mut i = start;
    let mut hashes = 0;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    let content_start = i;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            *line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'"'
            && bytes.len() - (i + 1) >= hashes
            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
        {
            return Some((&source[content_start..i], i + 1 + hashes));
        }
        i += 1;
    }
    Some((&source[content_start..], bytes.len()))
}

fn lex_quoted_string(source: &str, start: usize, line: &mut usize) -> (String, usize) {
    let mut out = String::new();
    let mut i = start + 1;
    while i < source.len() {
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == '"' {
            return (out, i);
        }
        if ch == '\n' {
            *line += 1;
            out.push(ch);
            continue;
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = source[i..].chars().next() else {
            break;
        };
        i += esc.len_utf8();
        match esc {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\n' | '\r' => {
                if esc == '\n' {
                    *line += 1;
                }
                while let Some(ws) = source[i..].chars().next() {
                    if matches!(ws, ' ' | '\t' | '\n' | '\r') {
                        if ws == '\n' {
                            *line += 1;
                        }
                        i += ws.len_utf8();
                    } else {
                        break;
                    }
                }
            }
            'x' => {
                if let Some(hex) = source.get(i..i + 2)
                    && let Ok(byte) = u8::from_str_radix(hex, 16)
                {
                    out.push(char::from(byte));
                    i += 2;
                }
            }
            'u' if source.as_bytes().get(i) == Some(&b'{') => {
                if let Some(close) = source[i + 1..].find('}') {
                    let hex: String = source[i + 1..i + 1 + close]
                        .chars()
                        .filter(|&c| c != '_')
                        .collect();
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(decoded) = char::from_u32(code)
                    {
                        out.push(decoded);
                    }
                    i += close + 2;
                }
            }
            other => out.push(other),
        }
    }
    (out, i)
}

fn lex_char_escape(source: &str, start: usize, line: &mut usize) -> usize {
    // `start` points at `\` inside `'...'` or `b'...'`.
    let mut i = start + 1;
    if let Some(ch) = source[i..].chars().next() {
        if ch == '\n' {
            *line += 1;
        }
        i += ch.len_utf8();
    }
    while i < source.len() {
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        if ch == '\n' {
            *line += 1;
            i += ch.len_utf8();
            break;
        }
        i += ch.len_utf8();
        if ch == '\'' {
            break;
        }
    }
    i
}

/// Tokenizes Rust source while tracking 1-based line numbers and skipping
/// comments, char literals, lifetimes, and string delimiters accurately.
pub fn tokenize(source: &str) -> Vec<Token> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line += 1;
            }
            i += 1;
            continue;
        }
        // Line comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string `r"..."` / `r#"..."#` or raw identifier `r#ident`.
        if b == b'r' {
            let start_line = line;
            if let Some((content, next)) = try_raw_string(source, i + 1, &mut line) {
                tokens.push(Token {
                    kind: TokenKind::String(content.to_string()),
                    line: start_line,
                });
                i = next;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'#')
                && source[i + 2..].chars().next().is_some_and(is_ident_start)
            {
                let (ident, next) = lex_ident(source, i + 2);
                tokens.push(Token {
                    kind: TokenKind::RawIdent(ident.to_string()),
                    line: start_line,
                });
                i = next;
                continue;
            }
        }
        // Byte/C string literals (`b"..."`, `br#"..."#`, `c"..."`, `cr#"..."#`)
        // and byte char literals (`b'...'`).
        if b == b'b' || b == b'c' {
            let start_line = line;
            if bytes.get(i + 1) == Some(&b'"') {
                let (content, next) = lex_quoted_string(source, i + 1, &mut line);
                tokens.push(Token {
                    kind: TokenKind::ByteString(content),
                    line: start_line,
                });
                i = next;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'r')
                && let Some((content, next)) = try_raw_string(source, i + 2, &mut line)
            {
                tokens.push(Token {
                    kind: TokenKind::ByteString(content.to_string()),
                    line: start_line,
                });
                i = next;
                continue;
            }
            if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                if bytes.get(i + 2) == Some(&b'\\') {
                    i = lex_char_escape(source, i + 2, &mut line);
                } else if let Some(ch) = source[i + 2..].chars().next() {
                    if ch == '\n' {
                        line += 1;
                    }
                    let after = i + 2 + ch.len_utf8();
                    i = if bytes.get(after) == Some(&b'\'') {
                        after + 1
                    } else {
                        after
                    };
                } else {
                    i += 2;
                }
                tokens.push(Token {
                    kind: TokenKind::Other,
                    line: start_line,
                });
                continue;
            }
        }
        if b == b'"' {
            let start_line = line;
            let (content, next) = lex_quoted_string(source, i, &mut line);
            tokens.push(Token {
                kind: TokenKind::String(content),
                line: start_line,
            });
            i = next;
            continue;
        }
        // Char literal or lifetime/label.
        if b == b'\'' {
            let start_line = line;
            let after = i + 1;
            if bytes.get(after) == Some(&b'\\') {
                i = lex_char_escape(source, after, &mut line);
            } else if let Some(ch) = source[after..].chars().next()
                && ch != '\''
                && ch != '\n'
                && ch != '\r'
                && bytes.get(after + ch.len_utf8()) == Some(&b'\'')
            {
                i = after + ch.len_utf8() + 1;
            } else {
                i = after;
                if bytes.get(i) == Some(&b'r')
                    && bytes.get(i + 1) == Some(&b'#')
                    && source[i + 2..].chars().next().is_some_and(is_ident_start)
                {
                    let (_, next) = lex_ident(source, i + 2);
                    i = next;
                } else if source[i..].chars().next().is_some_and(is_ident_start) {
                    let (_, next) = lex_ident(source, i);
                    i = next;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                line: start_line,
            });
            continue;
        }
        // Numeric literal (consume type suffix so `123u32` doesn't produce an
        // identifier token).
        if b.is_ascii_digit() {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Other,
                line,
            });
            continue;
        }
        let Some(ch) = source[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if is_ident_start(ch) {
            let (ident, next) = lex_ident(source, i);
            tokens.push(Token {
                kind: TokenKind::Ident(ident.to_string()),
                line,
            });
            i = next;
            continue;
        }
        i += ch.len_utf8();
        if ch.is_ascii_punctuation() {
            tokens.push(Token {
                kind: TokenKind::Punct(ch),
                line,
            });
        } else {
            tokens.push(Token {
                kind: TokenKind::Other,
                line,
            });
        }
    }
    tokens
}

/// Finds the index of the closing delimiter matching the opening delimiter at
/// `open`, or `tokens.len()` if unbalanced.
pub fn matching_delim(tokens: &[Token], open: usize, left: char, right: char) -> usize {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.is_punct(left) {
            depth += 1;
        } else if token.is_punct(right) {
            depth -= 1;
            if depth == 0 {
                return index;
            }
        }
    }
    tokens.len()
}

/// Parses an inner (`#![...]`) or outer (`#[...]`) attribute starting at `at`.
/// Returns `(is_inner, inside_slice, next_index)`.
pub fn parse_attr(tokens: &[Token], at: usize) -> Option<(bool, &[Token], usize)> {
    if !tokens.get(at)?.is_punct('#') {
        return None;
    }
    let (is_inner, bracket) = if tokens.get(at + 1).is_some_and(|t| t.is_punct('!')) {
        (true, at + 2)
    } else {
        (false, at + 1)
    };
    if !tokens.get(bracket)?.is_punct('[') {
        return None;
    }
    let close = matching_delim(tokens, bracket, '[', ']');
    if close >= tokens.len() {
        return None;
    }
    Some((is_inner, &tokens[bracket + 1..close], close + 1))
}

pub fn split_top_level_commas(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Punct('(' | '[' | '{') => depth += 1,
            TokenKind::Punct(')' | ']' | '}') => depth = depth.saturating_sub(1),
            TokenKind::Punct(',') if depth == 0 => {
                if start < index {
                    parts.push(&tokens[start..index]);
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

pub fn is_test_attr(inside: &[Token]) -> bool {
    let Some(last) = inside.last() else {
        return false;
    };
    if !last.is_keyword("test") {
        return false;
    }
    inside.len() == 1
        || inside[..inside.len() - 1]
            .iter()
            .all(|t| t.ident_name().is_some() || t.is_punct(':'))
}

/// What the parentheses of the attribute `name(...)` hold, without a comma at
/// the end.
fn attr_args<'a>(inside: &'a [Token], name: &str) -> Option<&'a [Token]> {
    if !inside.first()?.is_keyword(name) || !inside.get(1)?.is_punct('(') {
        return None;
    }
    let close = matching_delim(inside, 1, '(', ')');
    let args = inside.get(2..close)?;
    let args = match args.split_last() {
        Some((last, rest)) if last.is_punct(',') => rest,
        _ => args,
    };
    (close + 1 == inside.len()).then_some(args)
}

pub fn cfg_args(inside: &[Token]) -> Option<&[Token]> {
    attr_args(inside, "cfg")
}

/// The predicate of a `cfg_attr(...)`, and the attributes that it gives.
fn cfg_attr_args(inside: &[Token]) -> Option<(&[Token], Vec<&[Token]>)> {
    let mut parts = split_top_level_commas(attr_args(inside, "cfg_attr")?).into_iter();
    Some((parts.next()?, parts.collect()))
}

/// What a `cfg(...)` predicate is when `option` says what each option in it
/// is, by its key and any value, or `None` when that doesn't settle it.
fn cfg_value(expr: &[Token], option: &impl Fn(&str, Option<&str>) -> Option<bool>) -> Option<bool> {
    match expr {
        [name] if name.is_keyword("true") => Some(true),
        [name] if name.is_keyword("false") => Some(false),
        [name] => option(name.ident_name()?, None),
        [key, eq, value] if eq.is_punct('=') => option(key.ident_name()?, Some(value.as_str()?)),
        [op, open, ..] if open.is_punct('(') => {
            let close = matching_delim(expr, 1, '(', ')');
            if close + 1 != expr.len() {
                return None;
            }
            let values: Vec<Option<bool>> = split_top_level_commas(&expr[2..close])
                .into_iter()
                .map(|item| cfg_value(item, option))
                .collect();
            // One item of `all` that is false settles it, and one of `any`
            // that is true.
            let settled_by = |settles| match values.contains(&Some(settles)) {
                true => Some(settles),
                false => (!values.contains(&None)).then_some(!settles),
            };
            match op.ident_name()? {
                "not" => values.first()?.map(|value| !value),
                "all" => settled_by(false),
                "any" => settled_by(true),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether a `cfg(...)` predicate compiles only when `target_os = "linux"`.
pub fn is_linux_only_cfg(expr: &[Token]) -> bool {
    let elsewhere = |key: &str, value: Option<&str>| {
        (key == "target_os" && value == Some("linux")).then_some(false)
    };
    cfg_value(expr, &elsewhere) == Some(false)
}

/// Whether a `cfg(...)` predicate requires `test` (such as `#[cfg(test)]` or
/// `#[cfg(all(test, ...))]`).
pub fn is_test_cfg(expr: &[Token]) -> bool {
    let untested =
        |key: &str, value: Option<&str>| (key == "test" && value.is_none()).then_some(false);
    cfg_value(expr, &untested) == Some(false)
}

/// Which builds of a source file to read it for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Build {
    /// The tests that `cargo test` runs on a Mac. What is ignored isn't in it,
    /// and neither is what depends on an option that isn't known, such as a
    /// feature.
    MacTests,
    /// Every build for another system. What depends on an option that isn't
    /// known is in it.
    NotMac,
}

impl Build {
    fn cfg(self, expr: &[Token]) -> Option<bool> {
        cfg_value(expr, &|key, value| match (self, key, value) {
            (_, "target_os", Some("macos")) => Some(self == Build::MacTests),
            (Build::NotMac, ..) => None,
            (_, "test" | "debug_assertions" | "unix", None) => Some(true),
            (_, "windows", None) | (_, "target_os", _) => Some(false),
            (_, "target_arch", Some(arch)) => Some(arch == "aarch64"),
            (_, "target_family", Some(family)) => Some(family == "unix"),
            (_, "target_vendor", Some(vendor)) => Some(vendor == "apple"),
            (_, "target_pointer_width", Some(width)) => Some(width == "64"),
            _ => None,
        })
    }

    /// What this build makes of the attribute that holds `inside`: the
    /// attributes that a `cfg_attr` gives, or the attribute as it is. `None`
    /// means that the build doesn't have what the attribute is on. An inner
    /// attribute that stays becomes an outer one, on the item after it, which
    /// changes nothing that a reader of `compiled` looks for.
    fn attribute(self, inside: &[Token]) -> Option<Vec<Token>> {
        let is = |inside: &[Token], names: &[&str]| {
            (inside.first()).is_some_and(|t| names.iter().any(|name| t.is_keyword(name)))
        };
        if self == Build::MacTests && is(inside, &["ignore"]) {
            return None;
        }
        // A Mac's tests have only what is sure to be there, and any other
        // build may have what isn't.
        let has = |expr| self.cfg(expr).unwrap_or(self == Build::NotMac);
        if cfg_args(inside).is_some_and(|expr| !has(expr)) {
            return None;
        }
        if let Some((predicate, attributes)) = cfg_attr_args(inside) {
            match self.cfg(predicate) {
                Some(false) => return Some(Vec::new()),
                Some(true) => {
                    let given = attributes.into_iter().map(|inside| self.attribute(inside));
                    return Some(given.collect::<Option<Vec<_>>>()?.concat());
                }
                // It may leave the item out, or read another file for it.
                None if self == Build::MacTests
                    && (attributes.iter())
                        .any(|inside| is(inside, &["cfg", "cfg_attr", "ignore", "path"])) =>
                {
                    return None;
                }
                None => {}
            }
        }
        let line = inside.first().map_or(0, |token| token.line);
        let punct = |ch| Token {
            kind: TokenKind::Punct(ch),
            line,
        };
        let mut whole = vec![punct('#'), punct('[')];
        whole.extend_from_slice(inside);
        whole.push(punct(']'));
        Some(whole)
    }

    /// The tokens of a file, or of a block, that this build compiles.
    pub fn compiled(self, tokens: &[Token]) -> Vec<Token> {
        let mut kept = Vec::new();
        let mut at = 0;
        while at < tokens.len() {
            if tokens[at].is_punct('{') {
                let close = matching_delim(tokens, at, '{', '}');
                kept.push(tokens[at].clone());
                kept.extend(self.compiled(&tokens[at + 1..close]));
                at = close;
            }
            let mut attributes = Some(Vec::new());
            let start = at;
            while let Some((is_inner, inside, next)) = parse_attr(tokens, at) {
                let given = self.attribute(inside);
                if is_inner && given.is_none() {
                    return Vec::new();
                }
                attributes = attributes
                    .zip(given)
                    .map(|(all, given)| [all, given].concat());
                at = next;
            }
            match attributes {
                None => at = skip_item_or_stmt(tokens, at),
                Some(attributes) if at > start => kept.extend(attributes),
                Some(_) => {
                    kept.extend(tokens.get(at).cloned());
                    at += 1;
                }
            }
        }
        kept
    }
}

/// The names of the `#[test]` functions in `tokens`, at the top or in an
/// inline module. One in the body of a macro isn't there until something
/// calls the macro.
pub fn tests_in(tokens: &[Token]) -> Vec<String> {
    let mut names = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let (flags, start) = collect_outer_attrs(tokens, at);
        let item = skip_visibility(tokens, start);
        if tokens.get(item).is_some_and(|t| t.is_keyword("mod"))
            && tokens.get(item + 2).is_some_and(|t| t.is_punct('{'))
        {
            let close = matching_delim(tokens, item + 2, '{', '}');
            names.extend(tests_in(&tokens[item + 3..close]));
        }
        let function = skip_fn_qualifiers(tokens, item);
        if flags.is_test && tokens.get(function).is_some_and(|t| t.is_keyword("fn")) {
            names.extend(
                tokens
                    .get(function + 1)
                    .and_then(Token::ident_name)
                    .map(str::to_string),
            );
        }
        at = skip_item_or_stmt(tokens, start).max(at + 1);
    }
    names
}

pub fn has_file_cfg(tokens: &[Token], pred: fn(&[Token]) -> bool) -> bool {
    let mut at = 0;
    while let Some((is_inner, inside, next)) = parse_attr(tokens, at) {
        if !is_inner {
            break;
        }
        if cfg_args(inside).is_some_and(pred) {
            return true;
        }
        at = next;
    }
    false
}

pub fn has_file_linux_cfg(tokens: &[Token]) -> bool {
    has_file_cfg(tokens, is_linux_only_cfg)
}

pub fn has_file_test_cfg(tokens: &[Token]) -> bool {
    has_file_cfg(tokens, is_test_cfg)
}

/// A `path = "..."` attribute found on a `mod` item, either directly or inside
/// one or more `cfg_attr(...)` wrappers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathAttr {
    pub path: String,
    /// True when the `path` came from `cfg_attr(...)`, so the default module
    /// path also remains reachable.
    pub conditional: bool,
    /// True when an enclosing `cfg_attr(...)` predicate is Linux-only.
    pub is_linux_only: bool,
    /// True when an enclosing `cfg_attr(...)` predicate requires `test`.
    pub is_test_cfg: bool,
}

/// Candidate `#[path]` overrides collected on a `mod` item.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PathAttrs {
    pub entries: Vec<PathAttr>,
}

impl PathAttrs {
    /// True when at least one unconditional `#[path = "..."]` was present.
    pub fn has_unconditional(&self) -> bool {
        self.entries.iter().any(|entry| !entry.conditional)
    }
}

fn extract_attr_paths(
    tokens: &[Token],
    out: &mut PathAttrs,
    conditional: bool,
    linux_only: bool,
    test_cfg: bool,
) {
    let tokens = match tokens.last() {
        Some(token) if token.is_punct(',') => &tokens[..tokens.len() - 1],
        _ => tokens,
    };
    if let [key, eq, value] = tokens
        && key.is_keyword("path")
        && eq.is_punct('=')
        && let Some(path) = value.as_str()
    {
        out.entries.push(PathAttr {
            path: path.to_string(),
            conditional,
            is_linux_only: linux_only,
            is_test_cfg: test_cfg,
        });
        return;
    }
    if let Some((pred, attrs)) = cfg_attr_args(tokens) {
        let linux_only = linux_only || is_linux_only_cfg(pred);
        let test_cfg = test_cfg || is_test_cfg(pred);
        for attr in attrs {
            extract_attr_paths(attr, out, true, linux_only, test_cfg);
        }
    }
}

#[derive(Default)]
pub struct AttrFlags {
    pub is_test: bool,
    pub is_test_cfg: bool,
    pub is_linux_only: bool,
    pub paths: PathAttrs,
}

pub fn collect_outer_attrs(tokens: &[Token], mut at: usize) -> (AttrFlags, usize) {
    let mut flags = AttrFlags::default();
    while let Some((is_inner, inside, next)) = parse_attr(tokens, at) {
        if is_inner {
            break;
        }
        if is_test_attr(inside) {
            flags.is_test = true;
        }
        if let Some(expr) = cfg_args(inside) {
            flags.is_linux_only |= is_linux_only_cfg(expr);
            flags.is_test_cfg |= is_test_cfg(expr);
        }
        extract_attr_paths(inside, &mut flags.paths, false, false, false);
        at = next;
    }
    (flags, at)
}

/// Skips optional visibility (`pub`, `pub(...)`).
pub fn skip_visibility(tokens: &[Token], mut at: usize) -> usize {
    if tokens.get(at).is_some_and(|t| t.is_keyword("pub")) {
        at += 1;
        if tokens.get(at).is_some_and(|t| t.is_punct('(')) {
            let close = matching_delim(tokens, at, '(', ')');
            if close < tokens.len() {
                at = close + 1;
            }
        }
    }
    at
}

/// Skips optional function qualifiers (`default`, `const`, `async`, `unsafe`,
/// `extern "..."`).
pub fn skip_fn_qualifiers(tokens: &[Token], mut at: usize) -> usize {
    loop {
        match tokens.get(at).map(|t| &t.kind) {
            Some(TokenKind::Ident(word))
                if matches!(word.as_str(), "default" | "const" | "async" | "unsafe") =>
            {
                at += 1;
            }
            Some(TokenKind::Ident(word)) if word == "extern" => {
                at += 1;
                if tokens.get(at).and_then(Token::as_str).is_some() {
                    at += 1;
                }
            }
            _ => return at,
        }
    }
}

/// Advances past one statement, expression element, or item starting at `at`.
pub fn skip_item_or_stmt(tokens: &[Token], mut at: usize) -> usize {
    let (_, next) = collect_outer_attrs(tokens, at);
    at = next;
    if at >= tokens.len() {
        return at;
    }
    if tokens[at].is_punct('{') {
        let close = matching_delim(tokens, at, '{', '}');
        return (close + 1).min(tokens.len());
    }
    let after_vis = skip_visibility(tokens, at);
    let first_word = match tokens.get(after_vis).map(|t| &t.kind) {
        Some(TokenKind::Ident(word)) => Some(word.as_str()),
        _ => None,
    };
    let is_fn_item = tokens
        .get(skip_fn_qualifiers(tokens, after_vis))
        .is_some_and(|t| t.is_keyword("fn"));
    let is_const_item = first_word == Some("const")
        && !is_fn_item
        && !tokens.get(after_vis + 1).is_some_and(|t| t.is_punct('{'));
    let needs_semi = is_const_item || matches!(first_word, Some("let" | "static" | "use" | "type"));
    let is_item = after_vis > at
        || is_fn_item
        || matches!(
            first_word,
            Some("struct" | "enum" | "trait" | "impl" | "mod" | "union")
        );
    let mut depth = 0usize;
    while at < tokens.len() {
        match tokens[at].kind {
            TokenKind::Punct('(' | '[') => {
                depth += 1;
                at += 1;
            }
            TokenKind::Punct(')' | ']') => {
                if depth == 0 {
                    return at;
                }
                depth -= 1;
                at += 1;
            }
            TokenKind::Punct('}') if depth == 0 => {
                return at;
            }
            TokenKind::Punct('{') => {
                let close = matching_delim(tokens, at, '{', '}');
                at = (close + 1).min(tokens.len());
                if depth == 0 && !needs_semi {
                    if tokens.get(at).is_some_and(|t| t.is_keyword("else")) {
                        at += 1;
                        continue;
                    }
                    return at;
                }
            }
            TokenKind::Punct(';') if depth == 0 => {
                return at + 1;
            }
            TokenKind::Punct(',') if depth == 0 && !needs_semi && !is_item => {
                return at + 1;
            }
            _ => at += 1,
        }
    }
    at
}

/// A module or `include!` declaration extracted from Rust tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModItem {
    External {
        name: String,
        paths: PathAttrs,
        is_linux_only: bool,
        is_test_cfg: bool,
    },
    Inline {
        name: String,
        paths: PathAttrs,
        is_linux_only: bool,
        is_test_cfg: bool,
        items: Vec<ModItem>,
    },
    Include {
        path: String,
        is_linux_only: bool,
        is_test_cfg: bool,
    },
}

fn parse_include(tokens: &[Token], at: usize) -> Option<(String, usize)> {
    if !tokens.get(at)?.is_keyword("include") || !tokens.get(at + 1)?.is_punct('!') {
        return None;
    }
    let close = match tokens.get(at + 2)?.kind {
        TokenKind::Punct('(') => ')',
        TokenKind::Punct('[') => ']',
        TokenKind::Punct('{') => '}',
        _ => return None,
    };
    let path = tokens.get(at + 3)?.as_str()?;
    if tokens.get(at + 4).is_some_and(|t| t.is_punct(close)) {
        Some((path.to_string(), at + 5))
    } else if tokens.get(at + 4).is_some_and(|t| t.is_punct(','))
        && tokens.get(at + 5).is_some_and(|t| t.is_punct(close))
    {
        Some((path.to_string(), at + 6))
    } else {
        None
    }
}

/// Extracts `mod` declarations and literal `include!` directives from `tokens`,
/// propagating file-level `#![cfg(...)]` and item-level `#[cfg(...)]` flags.
pub fn parse_mod_items(tokens: &[Token]) -> Vec<ModItem> {
    let mut items = Vec::new();
    parse_mod_items_inner(tokens, false, false, &mut items);
    items
}

fn parse_mod_items_inner(tokens: &[Token], in_linux: bool, in_test: bool, out: &mut Vec<ModItem>) {
    let in_linux = in_linux || has_file_linux_cfg(tokens);
    let in_test = in_test || has_file_test_cfg(tokens);
    let mut at = 0;
    while at < tokens.len() {
        if let Some((true, _, next)) = parse_attr(tokens, at) {
            at = next;
            continue;
        }
        let (flags, item_start) = collect_outer_attrs(tokens, at);
        let item_linux = in_linux || flags.is_linux_only;
        let item_test = in_test || flags.is_test_cfg;
        let after_vis = skip_visibility(tokens, item_start);
        if tokens.get(after_vis).is_some_and(|t| t.is_keyword("mod"))
            && let Some(name) = tokens.get(after_vis + 1).and_then(Token::ident_name)
        {
            match tokens.get(after_vis + 2).map(|t| &t.kind) {
                Some(TokenKind::Punct(';')) => {
                    out.push(ModItem::External {
                        name: name.to_string(),
                        paths: flags.paths,
                        is_linux_only: item_linux,
                        is_test_cfg: item_test,
                    });
                    at = after_vis + 3;
                    continue;
                }
                Some(TokenKind::Punct('{')) => {
                    let close = matching_delim(tokens, after_vis + 2, '{', '}');
                    let body = &tokens[after_vis + 3..close.min(tokens.len())];
                    let mut inner = Vec::new();
                    parse_mod_items_inner(body, item_linux, item_test, &mut inner);
                    out.push(ModItem::Inline {
                        name: name.to_string(),
                        paths: flags.paths,
                        is_linux_only: item_linux,
                        is_test_cfg: item_test,
                        items: inner,
                    });
                    at = (close + 1).min(tokens.len());
                    continue;
                }
                _ => {}
            }
        }
        if let Some((path, next)) = parse_include(tokens, item_start) {
            out.push(ModItem::Include {
                path,
                is_linux_only: item_linux,
                is_test_cfg: item_test,
            });
            at = next;
            continue;
        }
        let end = skip_item_or_stmt(tokens, item_start)
            .min(tokens.len())
            .max(at + 1);
        scan_non_mod_item(&tokens[item_start..end], item_linux, item_test, out);
        at = end;
    }
}

fn scan_non_mod_item(slice: &[Token], item_linux: bool, item_test: bool, out: &mut Vec<ModItem>) {
    let mut pos = 0;
    while pos < slice.len() {
        if slice[pos].is_punct('{') {
            let close = matching_delim(slice, pos, '{', '}');
            parse_mod_items_inner(
                &slice[pos + 1..close.min(slice.len())],
                item_linux,
                item_test,
                out,
            );
            pos = (close + 1).min(slice.len());
            continue;
        }
        if slice[pos].is_punct('#') {
            let (sub_flags, next) = collect_outer_attrs(slice, pos);
            if next > pos {
                let sub_linux = item_linux || sub_flags.is_linux_only;
                let sub_test = item_test || sub_flags.is_test_cfg;
                if let Some((path, after)) = parse_include(slice, next) {
                    out.push(ModItem::Include {
                        path,
                        is_linux_only: sub_linux,
                        is_test_cfg: sub_test,
                    });
                    pos = after;
                    continue;
                }
                if slice.get(next).is_some_and(|t| t.is_punct('{')) {
                    let close = matching_delim(slice, next, '{', '}');
                    parse_mod_items_inner(
                        &slice[next + 1..close.min(slice.len())],
                        sub_linux,
                        sub_test,
                        out,
                    );
                    pos = (close + 1).min(slice.len());
                    continue;
                }
                pos = next;
                continue;
            }
        }
        if let Some((path, after)) = parse_include(slice, pos) {
            out.push(ModItem::Include {
                path,
                is_linux_only: item_linux,
                is_test_cfg: item_test,
            });
            pos = after;
            continue;
        }
        pos += 1;
    }
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir) => {}
                _ => normalized.push(component),
            },
            other => normalized.push(other),
        }
    }
    normalized
}

/// Whether `file` is a Cargo crate root or `mod.rs` inside `package_dir`, and
/// therefore owns its parent directory for bare `mod` declarations.
pub fn is_crate_root(package_dir: &Path, file: &Path) -> bool {
    let is_crate_root_dir = file
        .strip_prefix(package_dir)
        .ok()
        .and_then(|rel| rel.parent())
        .is_some_and(|parent| {
            matches!(
                parent.to_str(),
                Some("tests" | "src/bin" | "examples" | "benches")
            )
        });
    is_crate_root_dir
        || matches!(
            file.file_name().and_then(|n| n.to_str()),
            Some("lib.rs" | "main.rs" | "mod.rs")
        )
}

/// A module search directory together with the `cfg` flags accumulated from
/// enclosing modules and `cfg_attr(..., path = ...)` attributes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModDir {
    pub path: PathBuf,
    pub is_linux_only: bool,
    pub is_test_cfg: bool,
}

/// Directory scope for resolving external `mod` declarations and `#[path]`
/// attributes inside a file or inline module.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ModScope {
    pub default_dirs: Vec<ModDir>,
    pub attr_dirs: Vec<ModDir>,
    pub is_linux_only: bool,
    pub is_test_cfg: bool,
}

impl ModScope {
    /// Initial scope for `file`, given whether it owns its parent directory
    /// (crate roots, `mod.rs`, and files loaded via `#[path]`).
    pub fn for_file(file: &Path, owns_dir: bool, is_linux_only: bool, is_test_cfg: bool) -> Self {
        let normalized = normalize_path(file);
        let parent = normalized
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        let owns_dir = owns_dir || normalized.file_name().is_some_and(|name| name == "mod.rs");
        let default_dir = if owns_dir {
            parent.clone()
        } else {
            match normalized.file_stem() {
                Some(stem) => parent.join(stem),
                None => parent.clone(),
            }
        };
        Self {
            default_dirs: vec![ModDir {
                path: default_dir,
                is_linux_only,
                is_test_cfg,
            }],
            attr_dirs: vec![ModDir {
                path: parent,
                is_linux_only,
                is_test_cfg,
            }],
            is_linux_only,
            is_test_cfg,
        }
    }
}

/// How a module edge loads its target file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModEdgeKind {
    /// External `mod name;`. `owns_dir` is true when loaded via `#[path]` or
    /// `<name>/mod.rs`, and false when loaded via `<name>.rs`.
    Module { owns_dir: bool },
    /// Literal `include!("...")`, expanded in place within the enclosing
    /// module scope.
    Include,
}

/// A resolved target file referenced by a `mod` item or `include!` directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModEdge {
    pub path: PathBuf,
    pub kind: ModEdgeKind,
    pub is_linux_only: bool,
    pub is_test_cfg: bool,
}

/// How a caller directs `resolve_mod_items` after inspecting a `ModEdge`.
pub enum ResolveAction<T> {
    /// Continue walking without expanding the edge.
    Continue,
    /// For `ModEdgeKind::Include`, expand these parsed items in place within
    /// the enclosing module scope.
    Expand(Rc<[ModItem]>),
    /// Stop walking early and return `T`.
    Break(T),
}

/// Resolves every external `mod` and `include!` target reachable from `items`
/// in `file` under `scope`, expanding `include!` files in place when `visit`
/// returns `ResolveAction::Expand` while guarding against recursive includes.
pub fn resolve_mod_items<T, E>(
    file: &Path,
    items: &[ModItem],
    scope: &ModScope,
    visit: &mut impl FnMut(ModEdge) -> Result<ResolveAction<T>, E>,
) -> Result<ControlFlow<T>, E> {
    let normalized = normalize_path(file);
    let file_dir = normalized
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .to_path_buf();
    let mut include_stack = HashSet::from([normalized]);
    resolve_items_inner(items, &file_dir, scope, &mut include_stack, visit)
}

fn resolve_items_inner<T, E>(
    items: &[ModItem],
    file_dir: &Path,
    scope: &ModScope,
    include_stack: &mut HashSet<PathBuf>,
    visit: &mut impl FnMut(ModEdge) -> Result<ResolveAction<T>, E>,
) -> Result<ControlFlow<T>, E> {
    for item in items {
        match item {
            ModItem::External {
                name,
                paths,
                is_linux_only,
                is_test_cfg,
            } => {
                for entry in &paths.entries {
                    for dir in &scope.attr_dirs {
                        let edge = ModEdge {
                            path: normalize_path(&dir.path.join(&entry.path)),
                            kind: ModEdgeKind::Module { owns_dir: true },
                            is_linux_only: dir.is_linux_only
                                || *is_linux_only
                                || entry.is_linux_only,
                            is_test_cfg: dir.is_test_cfg || *is_test_cfg || entry.is_test_cfg,
                        };
                        if let ResolveAction::Break(done) = visit(edge)? {
                            return Ok(ControlFlow::Break(done));
                        }
                    }
                }
                if !paths.has_unconditional() {
                    for dir in &scope.default_dirs {
                        let edge_linux = dir.is_linux_only || *is_linux_only;
                        let edge_test = dir.is_test_cfg || *is_test_cfg;
                        let file_edge = ModEdge {
                            path: normalize_path(&dir.path.join(format!("{name}.rs"))),
                            kind: ModEdgeKind::Module { owns_dir: false },
                            is_linux_only: edge_linux,
                            is_test_cfg: edge_test,
                        };
                        if let ResolveAction::Break(done) = visit(file_edge)? {
                            return Ok(ControlFlow::Break(done));
                        }
                        let dir_edge = ModEdge {
                            path: normalize_path(&dir.path.join(name).join("mod.rs")),
                            kind: ModEdgeKind::Module { owns_dir: true },
                            is_linux_only: edge_linux,
                            is_test_cfg: edge_test,
                        };
                        if let ResolveAction::Break(done) = visit(dir_edge)? {
                            return Ok(ControlFlow::Break(done));
                        }
                    }
                }
            }
            ModItem::Inline {
                name,
                paths,
                is_linux_only,
                is_test_cfg,
                items,
            } => {
                let mut child_dirs = Vec::new();
                for dir in &scope.attr_dirs {
                    for entry in &paths.entries {
                        child_dirs.push(ModDir {
                            path: normalize_path(&dir.path.join(&entry.path)),
                            is_linux_only: dir.is_linux_only
                                || *is_linux_only
                                || entry.is_linux_only,
                            is_test_cfg: dir.is_test_cfg || *is_test_cfg || entry.is_test_cfg,
                        });
                    }
                }
                if !paths.has_unconditional() {
                    for dir in &scope.default_dirs {
                        child_dirs.push(ModDir {
                            path: normalize_path(&dir.path.join(name)),
                            is_linux_only: dir.is_linux_only || *is_linux_only,
                            is_test_cfg: dir.is_test_cfg || *is_test_cfg,
                        });
                    }
                }
                let child_scope = ModScope {
                    default_dirs: child_dirs.clone(),
                    attr_dirs: child_dirs,
                    is_linux_only: scope.is_linux_only || *is_linux_only,
                    is_test_cfg: scope.is_test_cfg || *is_test_cfg,
                };
                if let ControlFlow::Break(done) =
                    resolve_items_inner(items, file_dir, &child_scope, include_stack, visit)?
                {
                    return Ok(ControlFlow::Break(done));
                }
            }
            ModItem::Include {
                path,
                is_linux_only,
                is_test_cfg,
            } => {
                let inc_path = normalize_path(&file_dir.join(path));
                let edge_linux = scope.is_linux_only || *is_linux_only;
                let edge_test = scope.is_test_cfg || *is_test_cfg;
                let edge = ModEdge {
                    path: inc_path.clone(),
                    kind: ModEdgeKind::Include,
                    is_linux_only: edge_linux,
                    is_test_cfg: edge_test,
                };
                match visit(edge)? {
                    ResolveAction::Break(done) => return Ok(ControlFlow::Break(done)),
                    ResolveAction::Continue => {}
                    ResolveAction::Expand(inc_items) => {
                        if !include_stack.insert(inc_path.clone()) {
                            continue;
                        }
                        let inc_dir = inc_path
                            .parent()
                            .unwrap_or_else(|| Path::new(""))
                            .to_path_buf();
                        let inc_scope = ModScope {
                            default_dirs: scope
                                .default_dirs
                                .iter()
                                .map(|dir| ModDir {
                                    path: dir.path.clone(),
                                    is_linux_only: dir.is_linux_only || *is_linux_only,
                                    is_test_cfg: dir.is_test_cfg || *is_test_cfg,
                                })
                                .collect(),
                            attr_dirs: scope
                                .attr_dirs
                                .iter()
                                .map(|dir| ModDir {
                                    path: dir.path.clone(),
                                    is_linux_only: dir.is_linux_only || *is_linux_only,
                                    is_test_cfg: dir.is_test_cfg || *is_test_cfg,
                                })
                                .collect(),
                            is_linux_only: edge_linux,
                            is_test_cfg: edge_test,
                        };
                        let flow = resolve_items_inner(
                            &inc_items,
                            &inc_dir,
                            &inc_scope,
                            include_stack,
                            visit,
                        )?;
                        include_stack.remove(&inc_path);
                        if let ControlFlow::Break(done) = flow {
                            return Ok(ControlFlow::Break(done));
                        }
                    }
                }
            }
        }
    }
    Ok(ControlFlow::Continue(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::convert::Infallible;

    #[test]
    fn parse_mod_items_ignores_comments_strings_chars_and_lifetimes() {
        let source = r##"
            // mod ignored_line;
            /* mod ignored_block; /* mod nested_block; */ mod still_block; */
            const S: &str = "mod ignored_str; \" { }";
            const R: &str = r#"mod ignored_raw; { }"#;
            const B: &[u8] = b"mod ignored_bytes;";
            const C: char = '{';
            const Q: char = '\'';
            fn f<'a>(_: &'a str) { let r#mod = 1; }
            #[cfg(unix)]
            #[path = "custom/a.rs"]
            #[allow(dead_code)]
            pub(crate) mod alpha;
            #[cfg_attr(unix, allow(unused), path = r"custom/b.rs")]
            pub mod beta;
            #[path = "dir"]
            mod inline {
                pub mod r#type;
            }
            include!("part.rs");
        "##;
        assert_eq!(
            parse_mod_items(&tokenize(source)),
            vec![
                ModItem::External {
                    name: "alpha".to_string(),
                    paths: PathAttrs {
                        entries: vec![PathAttr {
                            path: "custom/a.rs".to_string(),
                            conditional: false,
                            is_linux_only: false,
                            is_test_cfg: false,
                        }],
                    },
                    is_linux_only: false,
                    is_test_cfg: false,
                },
                ModItem::External {
                    name: "beta".to_string(),
                    paths: PathAttrs {
                        entries: vec![PathAttr {
                            path: "custom/b.rs".to_string(),
                            conditional: true,
                            is_linux_only: false,
                            is_test_cfg: false,
                        }],
                    },
                    is_linux_only: false,
                    is_test_cfg: false,
                },
                ModItem::Inline {
                    name: "inline".to_string(),
                    paths: PathAttrs {
                        entries: vec![PathAttr {
                            path: "dir".to_string(),
                            conditional: false,
                            is_linux_only: false,
                            is_test_cfg: false,
                        }],
                    },
                    is_linux_only: false,
                    is_test_cfg: false,
                    items: vec![ModItem::External {
                        name: "type".to_string(),
                        paths: PathAttrs::default(),
                        is_linux_only: false,
                        is_test_cfg: false,
                    }],
                },
                ModItem::Include {
                    path: "part.rs".to_string(),
                    is_linux_only: false,
                    is_test_cfg: false,
                },
            ]
        );
    }

    #[test]
    fn tokenize_tracks_lines_across_comments_raw_strings_escapes_and_raw_idents() {
        let source = "\
/* line 1
   /* nested line 2 */
   line 3 */
let s = r#\"line 4
line 5\"#;
let c = \"line 6 \\
    cont\";
let r#mod = 42u32;
";
        let tokens = tokenize(source);
        let find = |pred: fn(&Token) -> bool| tokens.iter().find(|t| pred(t)).unwrap().line;
        assert_eq!(find(|t| t.as_str() == Some("line 4\nline 5")), 4);
        assert_eq!(find(|t| t.as_str() == Some("line 6 cont")), 6);
        assert_eq!(
            find(|t| t.kind == TokenKind::RawIdent("mod".to_string())),
            8
        );
        assert!(!tokens.iter().any(|t| t.is_keyword("mod")));
        assert!(!tokens.iter().any(|t| t.is_keyword("u32")));
    }

    #[test]
    fn resolve_mod_items_breaks_include_cycles_and_tracks_cfg_attr_predicates() {
        let a_path = PathBuf::from("/pkg/src/a.rs");
        let b_path = PathBuf::from("/pkg/src/b.rs");
        let a_items: Rc<[ModItem]> = Rc::from(parse_mod_items(&tokenize(
            "include!(\"b.rs\");\n#[cfg_attr(all(test, target_os = \"linux\"), path = \"linux_t.rs\")]\nmod imp;\n",
        )));
        let b_items: Rc<[ModItem]> = Rc::from(parse_mod_items(&tokenize("include!(\"a.rs\");\n")));
        let files = HashMap::from([(a_path.clone(), Rc::clone(&a_items)), (b_path, b_items)]);
        let scope = ModScope::for_file(&a_path, true, false, false);
        let mut edges = Vec::new();
        let _ = resolve_mod_items::<(), Infallible>(&a_path, &a_items, &scope, &mut |edge| {
            let expand = matches!(edge.kind, ModEdgeKind::Include)
                .then(|| files.get(&edge.path).cloned())
                .flatten();
            edges.push(edge);
            Ok(match expand {
                Some(items) => ResolveAction::Expand(items),
                None => ResolveAction::Continue,
            })
        });
        assert!(edges.iter().any(|e| {
            e.path == Path::new("/pkg/src/linux_t.rs") && e.is_linux_only && e.is_test_cfg
        }));
        assert!(edges.iter().any(|e| {
            e.path == Path::new("/pkg/src/imp.rs") && !e.is_linux_only && !e.is_test_cfg
        }));
    }
}
