//! Checks the arguments of `AGENT`, `OS`, `MODEL`, `EFFORT`, `MODE`, and
//! `COMPRESSION`, and reads them into typed [`Settings`].

use crate::{Error, Instruction};
use std::collections::HashSet;

/// What `AGENT` names: the harness and its version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub harness: Harness,
    /// An exact version or a channel, as written. `latest` when the line
    /// names none.
    pub version: String,
}

/// Defines an enum whose variants an Agentfile writes as fixed words.
macro_rules! names {
    ($(#[$meta:meta])* $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)*
        }

        impl $name {
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The word an Agentfile writes for this.
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)*
                }
            }

            /// The value that `name` names in an Agentfile, if any.
            pub fn from_name(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|known| known.name() == name)
            }
        }
    };
}
pub(crate) use names;

names! {
    Harness {
        Claude = "claude",
        Codex = "codex",
        Antigravity = "antigravity",
        OpenCode = "opencode",
    }
}

names! {
    /// The OS tier.
    #[derive(Default)]
    Os {
        Minimal = "minimal",
        Standard = "standard",
        #[default]
        Desktop = "desktop",
    }
}

names! {
    Effort {
        Low = "low",
        Medium = "medium",
        High = "high",
        Xhigh = "xhigh",
        Max = "max",
    }
}

names! {
    #[derive(Default)]
    Mode {
        Read = "read",
        Ask = "ask",
        Edit = "edit",
        #[default]
        Auto = "auto",
        Full = "full",
    }
}

/// A zstd level: `1` to `22`, or a fast mode from `-1` to `-7`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression(i8);

impl Compression {
    pub fn level(self) -> i8 {
        self.0
    }
}

impl Default for Compression {
    fn default() -> Self {
        Compression(3)
    }
}

/// The settings of an Agentfile, with the defaults filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub agent: Agent,
    pub os: Os,
    /// `None` leaves the harness's default model.
    pub model: Option<String>,
    /// `None` leaves the harness's default effort.
    pub effort: Option<Effort>,
    pub mode: Mode,
    pub compression: Compression,
}

impl Settings {
    /// The provider that `MODEL` names under OpenCode, which decides the key
    /// that `AUTH key` reads and the harness's hosts. Any other harness
    /// decides those alone, so it has none.
    pub fn provider(&self) -> Option<&str> {
        provider(self.agent.harness, self.model.as_deref())
    }

    /// Reads the settings from the instructions that [`crate::parse`]
    /// returned. It skips the other instructions, and returns every error it
    /// finds, in line order. Only the first of a repeated instruction
    /// counts, because the others have an error from [`crate::parse_lines`].
    pub fn read(instructions: &[Instruction]) -> Result<Settings, Vec<Error>> {
        let mut errors = Vec::new();
        let mut agent = None;
        let mut os = Os::default();
        let mut model = None;
        let mut effort = None;
        let mut mode = Mode::default();
        let mut compression = Compression::default();
        let mut seen = HashSet::new();
        for instruction in instructions {
            let first = seen.insert(&instruction.name);
            match setting(instruction) {
                None => {}
                Some(Err(message)) => errors.push(Error::new(instruction.line, message)),
                Some(Ok(_)) if !first => {}
                Some(Ok(Setting::Agent(value))) => agent = Some(value),
                Some(Ok(Setting::Os(value))) => os = value,
                Some(Ok(Setting::Model(value))) => model = Some(value),
                Some(Ok(Setting::Effort(value))) => effort = Some(value),
                Some(Ok(Setting::Mode(value))) => mode = value,
                Some(Ok(Setting::Compression(value))) => compression = value,
            }
        }
        if (agent.as_ref()).is_some_and(|agent| agent.harness == Harness::OpenCode) {
            errors.extend(check_opencode(instructions, model.as_deref(), effort));
            errors.extend(check_opencode_persist(instructions));
        }
        if !instructions
            .iter()
            .any(|instruction| instruction.name == "AGENT")
        {
            errors.push(Error::new(
                instructions.first().map_or(1, |first| first.line),
                "an Agentfile must start with `AGENT`".to_string(),
            ));
        }
        match agent {
            Some(agent) if errors.is_empty() => Ok(Settings {
                agent,
                os,
                model,
                effort,
                mode,
                compression,
            }),
            _ => {
                errors.sort_by_key(|error| error.line);
                Err(errors)
            }
        }
    }
}

/// The error of `model` and `effort`, which `instructions` set, under
/// OpenCode, if they have one. A `MODEL` that can't be read has an error of
/// its own.
fn check_opencode(
    instructions: &[Instruction],
    model: Option<&str>,
    effort: Option<Effort>,
) -> Option<Error> {
    let line = |name: &str| Some(instructions.iter().find(|it| it.name == name)?.line);
    let (name, message) = match (model.map(opencode_model), effort) {
        (Some(Err(message)), _) => ("MODEL", message),
        (None, Some(_)) if line("MODEL").is_none() => (
            "EFFORT",
            "`EFFORT` needs `MODEL` under OpenCode, because an effort is a variant of one model"
                .to_string(),
        ),
        (Some(Ok((_, Some(variant)))), Some(_)) => (
            "EFFORT",
            format!(
                "`MODEL` on line {} already names the variant `{variant}`, so `EFFORT` can't set one. Remove one of them",
                line("MODEL")?
            ),
        ),
        _ => return None,
    };
    Some(Error::new(line(name)?, message))
}

/// The error of each `PERSIST` line in `instructions` under OpenCode with no
/// `AUTH login`. Keeping the database would keep a sign-in that no line asked
/// for, because OpenCode leaves its bytes there after it signs out. An `AUTH`
/// that can't be read has an error of its own, and may be meant as one.
fn check_opencode_persist(instructions: &[Instruction]) -> Vec<Error> {
    let login = instructions.iter().any(|it| {
        it.name == "AUTH"
            && matches!(
                crate::secrets::auth(&it.arguments),
                Ok(crate::Auth::Login) | Err(_)
            )
    });
    (instructions.iter())
        .filter(|it| it.name == "PERSIST" && !login)
        .filter_map(|it| {
            // Keep the variants named so adding a `State` forces checking OpenCode's rule.
            let state @ (crate::State::Sessions | crate::State::Home) =
                crate::State::from_name(it.arguments.first()?)?;
            Some(Error::new(
                it.line,
                format!(
                    "`PERSIST {}` needs `AUTH {}` under OpenCode, because OpenCode keeps its history and its sign-in in one database. Add `AUTH {}`",
                    state.name(),
                    crate::Auth::Login.name(),
                    crate::Auth::Login.name(),
                ),
            ))
        })
        .collect()
}

/// The harness that `instructions` name, with the provider that
/// [`Settings::provider`] gives, if they name one that can be read.
pub(crate) fn named(instructions: &[Instruction]) -> Option<(Harness, Option<&str>)> {
    let argument = |name: &str| {
        let instruction = instructions.iter().find(|it| it.name == name)?;
        let [value] = instruction.arguments.as_slice() else {
            return None;
        };
        Some(value.as_str())
    };
    let harness = agent(argument("AGENT")?).ok()?.harness;
    Some((harness, provider(harness, argument("MODEL"))))
}

/// The provider that `model` names under `harness`, if it names one there.
fn provider(harness: Harness, model: Option<&str>) -> Option<&str> {
    match harness {
        Harness::OpenCode => Some(opencode_model(model?).ok()?.0),
        Harness::Claude | Harness::Codex | Harness::Antigravity => None,
    }
}

/// The provider that `model` names under OpenCode, and the variant, if it
/// names one. OpenCode leaves a model that it can't read out of its
/// configuration without a word, and one that it can't read in a command's file
/// takes the whole file with it, so such a model is an error here.
pub fn opencode_model(model: &str) -> Result<(&str, Option<&str>), String> {
    let reads = |part: &str| !part.is_empty() && !part.contains('#');
    if let Some((provider, rest)) = model.split_once('/') {
        let (name, variant) = match rest.split_once('#') {
            Some((name, variant)) => (name, Some(variant)),
            None => (rest, None),
        };
        if reads(provider) && reads(name) && variant.is_none_or(reads) {
            return Ok((provider, variant));
        }
    }
    Err(format!(
        "OpenCode's `MODEL` is `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`, with an optional `#<variant>` after it, but found `{model}`"
    ))
}

enum Setting {
    Agent(Agent),
    Os(Os),
    Model(String),
    Effort(Effort),
    Mode(Mode),
    Compression(Compression),
}

pub(crate) fn check(instruction: &Instruction) -> Result<(), Error> {
    match setting(instruction) {
        Some(Err(message)) => Err(Error::new(instruction.line, message)),
        _ => Ok(()),
    }
}

/// Reads one setting, or returns `None` for an instruction that isn't one.
fn setting(instruction: &Instruction) -> Option<Result<Setting, String>> {
    let name = instruction.name.as_str();
    let read: fn(&str) -> Result<Setting, String> = match name {
        "AGENT" => |value| agent(value).map(Setting::Agent),
        "OS" => |value| word("OS", value, Os::ALL, Os::name).map(Setting::Os),
        "MODEL" => |value| match value {
            "" => Err("`MODEL` needs a model name".to_string()),
            _ => Ok(Setting::Model(value.to_string())),
        },
        "EFFORT" => |value| word("EFFORT", value, Effort::ALL, Effort::name).map(Setting::Effort),
        "MODE" => |value| word("MODE", value, Mode::ALL, Mode::name).map(Setting::Mode),
        "COMPRESSION" => |value| compression(value).map(Setting::Compression),
        _ => return None,
    };
    Some(match instruction.arguments.as_slice() {
        [value] => read(value),
        [] => Err(format!("`{name}` needs an argument")),
        more => Err(format!(
            "`{name}` takes one argument, but found {}",
            more.len()
        )),
    })
}

/// Reads `<harness>[:<version>]`.
pub(crate) fn agent(value: &str) -> Result<Agent, String> {
    let (harness, version) = value.split_once(':').unwrap_or((value, "latest"));
    let harness = word("AGENT", harness, Harness::ALL, Harness::name)?;
    if version.is_empty() {
        return Err(format!(
            "`AGENT` needs a version after `:`, such as `{value}latest`"
        ));
    }
    Ok(Agent {
        harness,
        version: version.to_string(),
    })
}

/// Matches `value` exactly against the words that `name` takes.
pub(crate) fn word<T: Copy>(
    name: &str,
    value: &str,
    all: &[T],
    of: fn(T) -> &'static str,
) -> Result<T, String> {
    if let Some(&found) = all.iter().find(|&&known| of(known) == value) {
        return Ok(found);
    }
    let list = word_list(all, of);
    Err(format!("`{name}` takes {list}, but found `{value}`"))
}

/// Formats `all` as backticked words joined with commas and `or`.
pub(crate) fn word_list<T: Copy>(all: &[T], of: fn(T) -> &'static str) -> String {
    let quoted: Vec<String> = all
        .iter()
        .map(|&known| format!("`{}`", of(known)))
        .collect();
    match quoted.as_slice() {
        [first, second] => format!("{first} or {second}"),
        [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
        [] => String::new(),
    }
}

/// Reads a level written as a decimal integer, such as `19` or `-3`.
fn compression(value: &str) -> Result<Compression, String> {
    value
        .parse::<i8>()
        .ok()
        .filter(|level| (1..=22).contains(level) || (-7..=-1).contains(level))
        .map(Compression)
        .ok_or_else(|| {
            format!(
                "`COMPRESSION` takes a level from `1` to `22`, or from `-1` to `-7`, but found `{value}`"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_enum_names_round_trip() {
        for &harness in Harness::ALL {
            assert_eq!(Harness::from_name(harness.name()), Some(harness));
        }
        assert_eq!(Harness::from_name("Claude"), None);
        assert_eq!(Harness::from_name("unknown"), None);

        for &os in Os::ALL {
            assert_eq!(Os::from_name(os.name()), Some(os));
        }
        assert_eq!(Os::from_name("Desktop"), None);
        assert_eq!(Os::from_name("unknown"), None);

        for &effort in Effort::ALL {
            assert_eq!(Effort::from_name(effort.name()), Some(effort));
        }
        assert_eq!(Effort::from_name("High"), None);
        assert_eq!(Effort::from_name("unknown"), None);

        for &mode in Mode::ALL {
            assert_eq!(Mode::from_name(mode.name()), Some(mode));
        }
        assert_eq!(Mode::from_name("Auto"), None);
        assert_eq!(Mode::from_name("unknown"), None);
    }
}
