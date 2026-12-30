//! Checks the arguments of `ENV`, `SECRET`, `SEAL`, and `AUTH`, and reads
//! them into typed [`Secrets`].

use std::collections::HashMap;
use std::net::IpAddr;

use crate::settings::{named, names, word, word_list};
use crate::text::one_quoted_string;
use crate::{Error, ErrorKind, Harness, Instruction, Network, Os, read_argument};

/// One `ENV` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    pub key: String,
    /// The value in order, with its variables not yet expanded. An empty
    /// value has no parts.
    pub value: Vec<Part>,
}

/// A piece of an `ENV` value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// Text, with each `\$` already turned into `$`.
    Literal(String),
    /// `$NAME`, `${NAME}`, or `${NAME:-default}`, read from the host at run
    /// time.
    Variable {
        name: String,
        default: Option<String>,
    },
}

/// One `SECRET` or `SEAL` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Secret {
    pub name: String,
    /// The bound hosts: the `@<host>` list, or the defaults for a
    /// well-known name when the line has none.
    pub hosts: Vec<String>,
    pub visible: bool,
}

names! {
    /// How the harness signs in.
    Auth {
        Login = "login",
        Key = "key",
        Token = "token",
    }
}

/// The environment, secrets, seals, and sign-in of an Agentfile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Secrets {
    pub env: Vec<Env>,
    pub secrets: Vec<Secret>,
    pub seals: Vec<Secret>,
    /// `None` when there is no `AUTH` line.
    pub auth: Option<Auth>,
}

impl Secrets {
    /// Reads these values from the instructions that [`crate::parse`]
    /// returned. It skips the other instructions, and returns every error it
    /// finds, in line order.
    pub fn read(instructions: &[Instruction]) -> Result<Secrets, Vec<Error>> {
        let mut errors = Vec::new();
        let mut items = Vec::new();
        for instruction in instructions {
            match item(instruction) {
                None => {}
                Some(Err(error)) => errors.push(error),
                Some(Ok(item)) => items.push((instruction.line, item)),
            }
        }
        errors.extend(together(instructions, &items));
        if !errors.is_empty() {
            errors.sort_by_key(|error| error.line);
            return Err(errors);
        }
        let mut secrets = Secrets::default();
        for (_, item) in items {
            match item {
                Item::Env(env) => secrets.env.push(env),
                Item::Secret(secret) => secrets.secrets.push(secret),
                Item::Seal(seal) => secrets.seals.push(seal),
                Item::Auth(auth) => secrets.auth = Some(auth),
            }
        }
        Ok(secrets)
    }
}

/// What an adapter keeps for its harness, which `ENV`, `SECRET`, and `SEAL`
/// can't use. [`reserved`] checks an Agentfile against it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reserved<'a> {
    /// The harness, as an error names it.
    pub harness: &'a str,
    /// The variables `ap` and the adapter set.
    pub set: Vec<&'a str>,
    /// The variables `ap` sets in the `desktop` tier alone.
    pub desktop: &'a [&'a str],
    /// The variables the harness reads for sign-in.
    pub sign_in: &'a [&'a str],
    /// The host variable that `AUTH key` reads, which the agent sees only as
    /// a placeholder.
    pub key: &'a str,
    /// The harness's own hosts.
    pub hosts: &'a [&'a str],
    /// For a harness whose `MODEL` names a provider, the providers whose
    /// keys `AUTH key` knows. Empty for any other harness.
    pub providers: Vec<&'a str>,
}

impl<'a> Reserved<'a> {
    /// What every harness keeps, for an Agentfile whose `AGENT` names none
    /// that can be read: the names that `adapter` gives as set for each one.
    /// Sign-in, keys, and hosts depend on the harness, so it has none.
    pub(crate) fn by_every(adapter: impl Fn(Harness, Option<&str>) -> Reserved<'a>) -> Self {
        let mut each = Harness::ALL.iter().map(|&harness| adapter(harness, None));
        let first = each.next().unwrap_or_default();
        let set = each.fold(first.set, |mut set, other| {
            set.retain(|name| other.set.contains(name));
            set
        });
        Reserved {
            harness: "every harness",
            set,
            desktop: first.desktop,
            ..Reserved::default()
        }
    }
}

/// The errors from an `ENV` that sets a key in `reserved`, or that reads
/// the key `AUTH key` hides, from a `SECRET` or `SEAL` that uses one of
/// those names or binds one of the harness's hosts, and from `NETWORK` rules
/// that would decrypt one of those hosts, and from an `AUTH key` with no
/// provider whose key it knows, in line order. It skips the instructions that
/// have errors of their own.
pub fn reserved(instructions: &[Instruction], reserved: &Reserved) -> Vec<Error> {
    let harness = reserved.harness;
    let auth_key = instructions
        .iter()
        .find_map(|instruction| match item(instruction) {
            Some(Ok(Item::Auth(Auth::Key))) => Some(instruction.line),
            _ => None,
        });
    let desktop = match instructions.iter().find(|it| it.name == "OS") {
        Some(os) => os.arguments == [Os::Desktop.name()],
        None => Os::default() == Os::Desktop,
    };
    let sets =
        |name: &str| reserved.set.contains(&name) || (desktop && reserved.desktop.contains(&name));
    let mut errors = Vec::new();
    for instruction in instructions {
        let message = match item(instruction) {
            Some(Ok(Item::Env(Env { key, value }))) => {
                let reads_key = value.iter().any(
                    |part| matches!(part, Part::Variable { name, .. } if name == reserved.key),
                );
                if sets(&key) {
                    format!("`ap` sets `{key}` for {harness}, so `ENV` can't set it")
                } else if reserved.sign_in.contains(&key.as_str()) {
                    format!(
                        "{harness} reads `{key}` to sign in, so `ENV` can't set it. Use `AUTH` to sign it in"
                    )
                } else if let Some(auth) = auth_key
                    && reads_key
                {
                    let name = reserved.key;
                    format!(
                        "`ENV {key}` reads `${name}`, which `AUTH key` on line {auth} hides, so the agent would see its value. Remove this `ENV` line"
                    )
                } else {
                    continue;
                }
            }
            Some(Ok(
                Item::Secret(Secret { name, hosts, .. }) | Item::Seal(Secret { name, hosts, .. }),
            )) => {
                let what = &instruction.name;
                let own = hosts.iter().find(|host| {
                    let host = crate::network::normal(host);
                    (reserved.hosts.iter()).any(|own| own.eq_ignore_ascii_case(&host))
                });
                if sets(&name) {
                    format!("`ap` sets `{name}` for {harness}, so it can't be a `{what}`")
                } else if reserved.sign_in.contains(&name.as_str()) {
                    format!(
                        "{harness} reads `{name}` to sign in, so it can't be a `{what}`. Use `AUTH` to sign it in"
                    )
                } else if let Some(host) = own {
                    format!(
                        "`{host}` is one of {harness}'s own hosts, so `{name}` can't be bound to it. Use `AUTH` to sign {harness} in"
                    )
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        errors.push(Error::new(instruction.line, message));
    }
    errors.extend(crate::network::decrypting(
        instructions,
        harness,
        reserved.hosts,
    ));
    if let Some(line) = auth_key {
        let message = unknown_key(instructions, reserved);
        errors.extend(message.map(|message| Error::new(line, message)));
    }
    errors.sort_by_key(|error| error.line);
    errors
}

/// Why `AUTH key` has no key to read, when the provider that `MODEL` names
/// decides it and isn't one of `reserved`'s. A `MODEL` that can't be read has
/// an error of its own.
fn unknown_key(instructions: &[Instruction], reserved: &Reserved) -> Option<String> {
    let harness = reserved.harness;
    if reserved.providers.is_empty() {
        return None;
    }
    let Some(model) = instructions.iter().find(|it| it.name == "MODEL") else {
        return Some(format!(
            "`AUTH key` needs `MODEL` under {harness}, to know the provider whose key it reads"
        ));
    };
    let (_, provider) = named(instructions)?;
    let provider = provider?;
    (!reserved.providers.contains(&provider)).then(|| {
        format!(
            "`AUTH key` doesn't know the key of `{provider}`, the provider that `MODEL` on line {} names. In its place, write a `SECRET` line for that key, bound to the provider's host, and a `NETWORK` rule for that host, such as `SECRET <name> @<host>` and `NETWORK +<host>`",
            model.line
        )
    })
}

enum Item {
    Env(Env),
    Secret(Secret),
    Seal(Secret),
    Auth(Auth),
}

impl Item {
    /// The instruction this was read from, such as `SEAL`.
    fn instruction(&self) -> &'static str {
        match self {
            Item::Env(_) => "ENV",
            Item::Secret(_) => "SECRET",
            Item::Seal(_) => "SEAL",
            Item::Auth(_) => "AUTH",
        }
    }
}

pub(crate) fn check(instruction: &Instruction) -> Result<(), Error> {
    match item(instruction) {
        Some(Err(error)) => Err(error),
        _ => Ok(()),
    }
}

/// The errors between instructions, such as a key set twice. It skips the
/// instructions that have errors of their own.
pub(crate) fn check_together(instructions: &[Instruction]) -> Vec<Error> {
    let items: Vec<(usize, Item)> = instructions
        .iter()
        .filter_map(|instruction| match item(instruction) {
            Some(Ok(item)) => Some((instruction.line, item)),
            _ => None,
        })
        .collect();
    together(instructions, &items)
}

fn together(instructions: &[Instruction], items: &[(usize, Item)]) -> Vec<Error> {
    let mut errors = Vec::new();
    // The line of the first `ENV`, and of the first `SECRET` or `SEAL`, that
    // names each key.
    let mut env: HashMap<&str, usize> = HashMap::new();
    let mut held: HashMap<&str, (usize, &str)> = HashMap::new();
    let harness = named(instructions).map(|(harness, _)| harness);
    // `NETWORK` reports its own errors, and denies nothing until it has none.
    let network = Network::read(instructions).ok();
    for (line, item) in items {
        let mut fail = |message: String| errors.push(Error::new(*line, message));
        match item {
            Item::Env(Env { key, .. }) => {
                if let Some(first) = env.get(key.as_str()) {
                    fail(format!(
                        "`ENV` sets `{key}` twice, and line {first} already sets it"
                    ));
                } else if let Some((first, name)) = held.get(key.as_str()) {
                    fail(format!(
                        "`{key}` is a `{name}` on line {first}, so `ENV` can't set it"
                    ));
                }
                env.entry(key).or_insert(*line);
            }
            Item::Secret(Secret {
                name: key, hosts, ..
            })
            | Item::Seal(Secret {
                name: key, hosts, ..
            }) => {
                let name = item.instruction();
                for host in hosts {
                    if network.as_ref().is_some_and(|network| network.denies(host)) {
                        // A rule can't end with a dot.
                        let rule = crate::network::normal(host);
                        fail(format!(
                            "`NETWORK` denies `{host}`, a bound host of `{key}`. Allow it, such as with `NETWORK +{rule}`"
                        ));
                    }
                }
                if let Some(first) = env.get(key.as_str()) {
                    fail(format!(
                        "`ENV` sets `{key}` on line {first}, so it can't be a `{name}`"
                    ));
                } else if let Some((first, other)) = held.get(key.as_str()) {
                    fail(if *other == name {
                        format!(
                            "`{name}` names `{key}` twice, and line {first} already names it. Put its hosts and `visible` on one line"
                        )
                    } else {
                        format!(
                            "`{key}` is a `{other}` on line {first}, so it can't be a `{name}` too"
                        )
                    });
                }
                held.entry(key).or_insert((*line, name));
            }
            Item::Auth(Auth::Token)
                if harness.is_some_and(|harness| harness != Harness::Claude) =>
            {
                fail(format!(
                    "`AUTH` `{}` works only with Claude Code, so it needs `AGENT {}`",
                    Auth::Token.name(),
                    Harness::Claude.name(),
                ));
            }
            Item::Auth(_) => {}
        }
    }
    errors.extend(reads_hidden(items));
    errors
}

/// The errors from an `ENV` value that reads the host variable of a hidden
/// `SECRET` or `SEAL`, on a line before it or after.
fn reads_hidden(items: &[(usize, Item)]) -> Vec<Error> {
    // The first line and instruction that name each secret or seal, and
    // whether it is visible. [`together`] fails a name on a later line.
    let mut secrets: HashMap<&str, (usize, &str, bool)> = HashMap::new();
    for (line, item) in items {
        if let Item::Secret(Secret { name, visible, .. })
        | Item::Seal(Secret { name, visible, .. }) = item
        {
            let what = item.instruction();
            secrets.entry(name).or_insert((*line, what, *visible));
        }
    }
    let mut errors = Vec::new();
    for (line, item) in items {
        let Item::Env(Env { key, value }) = item else {
            continue;
        };
        let mut named = Vec::new();
        for part in value {
            if let Part::Variable { name, .. } = part
                && let Some((first, what, false)) = secrets.get(name.as_str())
                && !named.contains(&name)
            {
                named.push(name);
                errors.push(Error::new(
                    *line,
                    format!(
                        "`ENV {key}` reads `${name}`, which line {first} makes a hidden `{what}`, so the agent would see its value. Remove this `ENV` line, or mark `{name}` `visible`"
                    ),
                ));
            }
        }
    }
    errors
}

/// Reads one instruction, or returns `None` for one this module doesn't
/// read.
fn item(instruction: &Instruction) -> Option<Result<Item, Error>> {
    let line = instruction.line;
    let arguments = instruction.arguments.as_slice();
    Some(match instruction.name.as_str() {
        "ENV" => env(line, arguments.first().map_or("", String::as_str)).map(Item::Env),
        "SECRET" => secret("SECRET", arguments)
            .map(Item::Secret)
            .map_err(|message| Error::new(line, message)),
        "SEAL" => secret("SEAL", arguments)
            .map(Item::Seal)
            .map_err(|message| Error::new(line, message)),
        "AUTH" => auth(arguments)
            .map(Item::Auth)
            .map_err(|message| Error::new(line, message)),
        _ => return None,
    })
}

/// Reads `<key> <value>`, where `rest` is the rest of the line.
fn env(line: usize, rest: &str) -> Result<Env, Error> {
    let fail = |message: String| Error::new(line, message);
    if rest.is_empty() {
        return Err(fail("`ENV` needs a key and a value".to_string()));
    }
    let (key, after) = read_argument(rest).map_err(fail)?;
    if rest.starts_with("--") {
        return Err(Error::with_kind(
            line,
            ErrorKind::ReservedFlag,
            format!("an Agentfile has no flags, but found `{key}`. Quote it to use it as a key"),
        ));
    }
    if key.is_empty() {
        return Err(fail("`ENV` needs a key before its value".to_string()));
    }
    if key.contains('=') {
        return Err(fail(format!(
            "an `ENV` key can't hold `=`, but found `{key}`. Put a space between the key and the value"
        )));
    }
    let text = after.trim();
    if text.is_empty() {
        return Err(fail(format!(
            "`ENV` needs a value after `{key}`. Write `\"\"` for an empty one"
        )));
    }
    let text = one_quoted_string(text).unwrap_or_else(|| text.to_string());
    Ok(Env {
        key,
        value: parts(&text).map_err(fail)?,
    })
}

/// Splits an `ENV` value into its literal text and its variables.
fn parts(value: &str) -> Result<Vec<Part>, String> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut rest = value;
    let push = |parts: &mut Vec<Part>, text: &mut String, part| {
        if !text.is_empty() {
            parts.push(Part::Literal(std::mem::take(text)));
        }
        parts.push(part);
    };
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("\\$") {
            text.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("${") {
            let Some(end) = after.find('}') else {
                return Err(format!("`${{` is never closed in `{value}`"));
            };
            let inner = &after[..end];
            let (name, default) = match inner.split_once(":-") {
                Some((name, default)) => (name, Some(default_of(inner, default)?)),
                None => (inner, None),
            };
            if !is_variable_name(name) {
                return Err(format!(
                    "`${{{inner}}}` needs a variable name, optionally followed by `:-` and a default"
                ));
            }
            let name = name.to_string();
            push(&mut parts, &mut text, Part::Variable { name, default });
            rest = &after[end + 1..];
        } else if let Some(after) = rest.strip_prefix('$')
            && let length @ 1.. = name_length(after)
        {
            let name = after[..length].to_string();
            push(
                &mut parts,
                &mut text,
                Part::Variable {
                    name,
                    default: None,
                },
            );
            rest = &after[length..];
        } else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if !text.is_empty() {
        parts.push(Part::Literal(text));
    }
    Ok(parts)
}

/// The default in `${<inner>}`. It is literal, apart from `\$`, and a `$`
/// that would start a variable is an error.
fn default_of(inner: &str, default: &str) -> Result<String, String> {
    let mut value = String::new();
    let mut rest = default;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("\\$") {
            value.push('$');
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix('$')
            && (after.starts_with('{') || name_length(after) > 0)
        {
            return Err(format!(
                "the default in `${{{inner}}}` can't use a variable. Write `\\$` for a dollar sign"
            ));
        }
        value.push(c);
        rest = &rest[c.len_utf8()..];
    }
    Ok(value)
}

/// Whether `text` is a whole variable name: an ASCII letter or `_`, then
/// ASCII letters, digits, and `_`.
pub fn is_variable_name(text: &str) -> bool {
    !text.is_empty() && name_length(text) == text.len()
}

/// The length of the variable name at the start of `text`, as
/// [`is_variable_name`] says. Zero when `text` starts with no name.
fn name_length(text: &str) -> usize {
    let mut chars = text.chars();
    if !chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return 0;
    }
    1 + chars
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .count()
}

/// Reads `<name> [@<host>...] [visible]` for `SECRET` or `SEAL`.
pub(crate) fn secret(instruction: &str, arguments: &[String]) -> Result<Secret, String> {
    let Some((name, rest)) = arguments.split_first() else {
        return Err(format!("`{instruction}` needs a name"));
    };
    if name.is_empty() || name.starts_with('@') || name == "visible" {
        return Err(format!(
            "`{instruction}` needs a name first, but found `{name}`"
        ));
    }
    if name.contains('=') {
        return Err(format!(
            "a `{instruction}` name can't hold `=`, but found `{name}`"
        ));
    }
    let (visible, listed) = match rest.split_last() {
        Some((last, before)) if last == "visible" => (true, before),
        _ => (false, rest),
    };
    let mut hosts = Vec::new();
    for argument in listed {
        if argument == "visible" {
            return Err("`visible` must be the last argument".to_string());
        }
        let Some(host) = argument.strip_prefix('@') else {
            return Err(format!(
                "`{instruction}` takes `@<host>` after its name, and then an optional `visible`, but found `{argument}`"
            ));
        };
        if !crate::network::names_bound_host(host) {
            let address = crate::network::normal(host).parse::<IpAddr>().is_ok();
            return Err(if address {
                format!(
                    "`{argument}` can't be a bound host, because a TLS server name can't hold an IP address. Use a host name"
                )
            } else {
                format!("`{argument}` isn't `@` and a host name")
            });
        }
        hosts.push(host.to_string());
    }
    if hosts.is_empty() {
        hosts = default_hosts(name)
            .iter()
            .map(|host| host.to_string())
            .collect();
    }
    if hosts.is_empty() && !visible {
        return Err(format!(
            "`{name}` is hidden, so `{instruction}` needs `@<host>` for the hosts it is sent to, or `visible`"
        ));
    }
    Ok(Secret {
        name: name.clone(),
        hosts,
        visible,
    })
}

/// The adapter defaults for well-known names, from the table under SECRET in
/// SPEC.md.
fn default_hosts(name: &str) -> &'static [&'static str] {
    match name {
        "ANTHROPIC_API_KEY" => &["api.anthropic.com"],
        "OPENAI_API_KEY" | "CODEX_API_KEY" => &["api.openai.com"],
        "GEMINI_API_KEY" => &["generativelanguage.googleapis.com"],
        "GITHUB_TOKEN" | "GH_TOKEN" => &["github.com", "api.github.com"],
        _ => &[],
    }
}

pub(crate) fn auth(arguments: &[String]) -> Result<Auth, String> {
    match arguments {
        [value] => word("AUTH", value, Auth::ALL, Auth::name),
        [] => Err(format!("`AUTH` needs {}", word_list(Auth::ALL, Auth::name))),
        more => Err(format!(
            "`AUTH` takes one argument, but found {}",
            more.len()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_names_round_trip() {
        for &auth in Auth::ALL {
            assert_eq!(Auth::from_name(auth.name()), Some(auth));
        }
        assert_eq!(Auth::from_name("Key"), None);
        assert_eq!(Auth::from_name("unknown"), None);
    }
}
